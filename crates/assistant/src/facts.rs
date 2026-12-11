//! Fact cards: the only place a number reaches the operator.
//!
//! The model cites a value by its address, a row's `source_id` and an RFC 6901 JSON Pointer into
//! the row's fields. [`resolve`] copies that one leaf out of a row the server kept this turn, with
//! its vehicle, unit and freshness. The model never writes a value into a card.

use serde::Serialize;
use serde_json::{Map, Value};
use utoipa::ToSchema;

use crate::Fleet;
use crate::evidence::{EvidenceProblem, EvidenceRow};
use crate::provider::RawFact;
use crate::tools::{ListCount, ToolRows};
use crate::unit::{self, FactUnit};

/// A value the server read this turn, shown to the operator as a card. Only [`resolve`] builds
/// one, from a row the server kept; there is no public constructor and no `Deserialize`.
///
/// ```compile_fail
/// use assistant::{FactCard, FactFreshness, FactQuantity, FactValue};
/// let _ = FactCard {
///     vehicle: None,
///     source_id: String::new(),
///     quantity: FactQuantity::ListLength { list: String::new() },
///     value: FactValue::Flag { value: true },
///     freshness: FactFreshness::Read { at_ms: 0 },
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FactCard {
    /// A vehicle known at turn start, or `None` when the row names no vehicle.
    vehicle: Option<u8>,
    /// The row it was read from: `<tool>#<call>`, `<tool>#<call>/<field>/<i>`, `turn/now`.
    source_id: String,
    quantity: FactQuantity,
    value: FactValue,
    freshness: FactFreshness,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FactQuantity {
    /// A leaf of the row by its JSON Pointer: `/battery/value/remaining_pct`.
    Field { path: String },
    /// The length of a list this call returned, as `ToolRows` named it. Not a total over pages.
    ListLength { list: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FactValue {
    /// A float, or an integer within ±(2^53−1).
    Number {
        #[schema(value_type = f64)]
        value: serde_json::Number,
        unit: Option<FactUnit>,
    },
    /// An integer outside ±(2^53−1), as its decimal digits, so the screen never rounds it.
    BigInteger {
        digits: String,
        unit: Option<FactUnit>,
    },
    /// A wall time, Unix milliseconds.
    Instant {
        at_ms: i64,
    },
    Text {
        value: String,
    },
    Flag {
        value: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "basis", rename_all = "snake_case")]
pub enum FactFreshness {
    /// The vehicle reported it at `at_ms`, as the row's ops `Observed` wrapper says. `stale` is
    /// the wrapper's own verdict.
    Observed { at_ms: i64, stale: bool },
    /// The row says nothing about when. The server read it at `at_ms`.
    Read { at_ms: i64 },
}

impl FactCard {
    /// The card as one line the next turn's model reads with the conversation: its vehicle, row,
    /// field and value.
    pub(crate) fn remembered(&self) -> String {
        let vehicle = self.vehicle.map_or_else(
            || "-".to_owned(),
            |sysid| format!("{{{{vehicle:{sysid}}}}}"),
        );
        let quantity = match &self.quantity {
            FactQuantity::Field { path } => path.clone(),
            FactQuantity::ListLength { list } => format!("length of {list}"),
        };
        let with_unit = |number: String, unit: &Option<FactUnit>| match unit {
            Some(unit) => format!(
                "{number} {}",
                serde_json::json!(unit).as_str().unwrap_or("")
            ),
            None => number,
        };
        let value = match &self.value {
            FactValue::Number { value, unit } => with_unit(value.to_string(), unit),
            FactValue::BigInteger { digits, unit } => with_unit(digits.clone(), unit),
            FactValue::Instant { at_ms } => format!("{at_ms} Unix ms"),
            FactValue::Text { value } => format!("{value:?}"),
            FactValue::Flag { value } => value.to_string(),
        };
        format!("card {vehicle} {} {quantity} = {value}", self.source_id)
    }
}

/// What a turn's answer may cite: the turn rows and every kept call, with the vehicles and names
/// read once at turn start.
pub(crate) struct FactSource<'a> {
    pub(crate) turn_rows: &'a [EvidenceRow],
    pub(crate) turn_at_ms: i64,
    pub(crate) calls: &'a [ToolRows],
    pub(crate) fleet: &'a Fleet,
}

/// The largest integer a browser's `JSON.parse` reads exactly: 2^53 - 1.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// One address to a card, or why there is none (`UnknownFact`, `NotAFact`). The resolve rules of
/// design section 4.1 run in order, and the first that applies decides.
pub(crate) fn resolve(source: &FactSource, address: &RawFact) -> Result<FactCard, EvidenceProblem> {
    let row = find_row(source, &address.source_id).ok_or(EvidenceProblem::UnknownFact)?;
    let segments = parse_pointer(&address.path);
    if is_operator_text(&address.source_id, segments.as_deref()) {
        return Err(EvidenceProblem::NotAFact);
    }
    let segments = segments.ok_or(EvidenceProblem::UnknownFact)?;
    let (call, fields) = match row {
        Row::Turn(row) => (None, &row.fields),
        Row::Call { call, row } => {
            if let Some(count) = list_count(call, &address.source_id, &segments) {
                return list_length(call, count);
            }
            let row = row.ok_or(EvidenceProblem::UnknownFact)?;
            (Some((call, row)), &row.fields)
        }
    };
    let leaf = Leaf::walk(fields, &segments).ok_or(EvidenceProblem::UnknownFact)?;
    let item_of_sysids = call.is_some_and(|(call, row)| call.is_sysid_list_item(&row.source_id));
    if item_of_sysids || segments.iter().any(|segment| excluded_key(segment)) {
        return Err(EvidenceProblem::NotAFact);
    }
    let read_at_ms = call.map_or(source.turn_at_ms, |(call, _)| call.read_at_ms);
    let freshness = leaf.freshness(read_at_ms)?;
    let sysid = leaf
        .nearest_sysid()
        .or_else(|| call.and_then(|(call, row)| call.parent_sysid(&row.source_id)));
    let vehicle = match sysid {
        None => None,
        Some(sysid) => Some(
            sysid
                .as_u64()
                .or_else(|| sysid.as_str().and_then(|text| text.parse().ok()))
                .and_then(|sysid| u8::try_from(sysid).ok())
                .filter(|sysid| source.fleet.contains_key(sysid))
                .ok_or(EvidenceProblem::NotAFact)?,
        ),
    };
    let key = leaf.key.unwrap_or_default();
    if let Some((call, _)) = call
        && echoes_an_argument(call, leaf.value, key)
    {
        return Err(EvidenceProblem::NotAFact);
    }
    Ok(FactCard {
        vehicle,
        source_id: address.source_id.clone(),
        quantity: FactQuantity::Field {
            path: canonical_pointer(&segments),
        },
        value: value_of(leaf.value, key).ok_or(EvidenceProblem::UnknownFact)?,
        freshness,
    })
}

/// Whether an integer leaf under `key` is a wall time in Unix milliseconds, shown as an
/// [`FactValue::Instant`]. Every integer field the API documents as Unix milliseconds is one.
pub fn is_instant_key(key: &str) -> bool {
    matches!(key, "at" | "wall_ms" | "at_ms" | "at_wall")
        || key.ends_with("_at")
        || key.ends_with("_at_ms")
        || key.ends_with("_unix_ms")
}

/// A key whose leaves are never facts: a vehicle's sysid, or a monotonic clock reading.
fn excluded_key(key: &str) -> bool {
    is_sysid_key(key) || matches!(key, "mono_ms" | "at_mono")
}

/// A `sysid` value: a number, or the digits of one, as some rows write it.
fn is_sysid_value(value: &Value) -> bool {
    value.is_number()
        || value
            .as_str()
            .is_some_and(|text| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
}

fn is_sysid_key(key: &str) -> bool {
    matches!(key, "sysid" | "sysids") || key.ends_with("_sysid") || key.ends_with("_sysids")
}

/// The operator's own words: the screen row, and the words that asked for a period.
fn is_operator_text(source_id: &str, segments: Option<&[String]>) -> bool {
    source_id == "turn/screen"
        || source_id.starts_with("turn/period/") && segments.is_some_and(|s| s == ["asked"])
}

enum Row<'a> {
    Turn(&'a EvidenceRow),
    /// A kept call's row, or its base id when the call made no base row.
    Call {
        call: &'a ToolRows,
        row: Option<&'a EvidenceRow>,
    },
}

fn find_row<'a>(source: &FactSource<'a>, source_id: &str) -> Option<Row<'a>> {
    if let Some(row) = source
        .turn_rows
        .iter()
        .find(|row| row.source_id == source_id)
    {
        return Some(Row::Turn(row));
    }
    let call = source.calls.iter().find(|call| {
        let base = call.base();
        source_id
            .strip_prefix(base.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })?;
    let row = call.rows.iter().find(|row| row.source_id == source_id);
    (row.is_some() || source_id == call.base()).then_some(Row::Call { call, row })
}

/// The count a list-length citation names: `/<field>` of a call's base id, or `""` for a list
/// the tool returned whole.
fn list_count<'a>(
    call: &'a ToolRows,
    source_id: &str,
    segments: &[String],
) -> Option<&'a ListCount> {
    if source_id != call.base() {
        return None;
    }
    let field = match segments {
        [] => None,
        [field] => Some(field.as_str()),
        _ => return None,
    };
    call.counts
        .iter()
        .find(|count| count.field.as_deref() == field)
}

fn list_length(call: &ToolRows, count: &ListCount) -> Result<FactCard, EvidenceProblem> {
    let len = Value::from(count.len);
    if echoes_an_argument(call, &len, "") {
        return Err(EvidenceProblem::NotAFact);
    }
    let Value::Number(len) = len else {
        unreachable!("a length is a number")
    };
    Ok(FactCard {
        vehicle: None,
        source_id: call.base(),
        quantity: FactQuantity::ListLength {
            list: count.name.clone(),
        },
        value: FactValue::Number {
            value: len,
            unit: None,
        },
        freshness: FactFreshness::Read {
            at_ms: call.read_at_ms,
        },
    })
}

impl ToolRows {
    fn base(&self) -> String {
        format!("{}#{}", self.tool, self.call)
    }

    /// `(field, index)` of an item row: `<base>/<field>/<i>`, or `<base>/<i>` with no field.
    fn item<'a>(&self, source_id: &'a str) -> Option<(Option<&'a str>, &'a str)> {
        let rest = source_id
            .strip_prefix(self.base().as_str())?
            .strip_prefix('/')?;
        match rest.rsplit_once('/') {
            Some((field, index)) => Some((Some(field), index)),
            None => Some((None, rest)),
        }
    }

    /// A row of a list of sysids: a list field named like a sysid, or every item of a tool whose
    /// name ends in `sysids`.
    fn is_sysid_list_item(&self, source_id: &str) -> bool {
        match self.item(source_id) {
            Some((Some(field), _)) => is_sysid_key(field),
            Some((None, _)) => self.tool.ends_with("sysids"),
            None => false,
        }
    }

    /// The `sysid` of the object a list item was split from: an item row takes its parent's
    /// vehicle when it names none itself.
    fn parent_sysid(&self, source_id: &str) -> Option<&Value> {
        let (Some(_), _) = self.item(source_id)? else {
            return None;
        };
        let base = self.base();
        let parent = self.rows.iter().find(|row| row.source_id == base)?;
        parent
            .fields
            .get("sysid")
            .filter(|sysid| is_sysid_value(sysid))
    }
}

/// An RFC 6901 pointer as its unescaped segments. `None` when it is not one: it does not start
/// with `/`, or a `~` is not `~0` or `~1`.
pub(crate) fn parse_pointer(path: &str) -> Option<Vec<String>> {
    if path.is_empty() {
        return Some(Vec::new());
    }
    path.strip_prefix('/')?
        .split('/')
        .map(|segment| {
            let mut out = String::with_capacity(segment.len());
            let mut chars = segment.chars();
            while let Some(c) = chars.next() {
                match c {
                    '~' => match chars.next() {
                        Some('0') => out.push('~'),
                        Some('1') => out.push('/'),
                        _ => return None,
                    },
                    c => out.push(c),
                }
            }
            Some(out)
        })
        .collect()
}

/// The pointer re-encoded from the segments it found, never the model's spelling.
pub(crate) fn canonical_pointer(segments: &[String]) -> String {
    segments
        .iter()
        .map(|segment| format!("/{}", segment.replace('~', "~0").replace('/', "~1")))
        .collect()
}

/// A scalar leaf and the objects on the way to it.
struct Leaf<'a> {
    /// Each object the path passes through, from the row's fields down, with the segment taken
    /// out of it.
    objects: Vec<(&'a Map<String, Value>, &'a str)>,
    /// The last object key on the path: the leaf's own key, or its list's key.
    key: Option<&'a str>,
    value: &'a Value,
}

impl<'a> Leaf<'a> {
    fn walk(fields: &'a Map<String, Value>, segments: &'a [String]) -> Option<Leaf<'a>> {
        let (first, rest) = segments.split_first()?;
        let mut objects = vec![(fields, first.as_str())];
        let mut key = Some(first.as_str());
        let mut value = fields.get(first)?;
        for segment in rest {
            value = match value {
                Value::Object(object) => {
                    objects.push((object, segment.as_str()));
                    key = Some(segment.as_str());
                    object.get(segment)?
                }
                Value::Array(items) => items.get(array_index(segment)?)?,
                _ => return None,
            };
        }
        matches!(value, Value::Number(_) | Value::String(_) | Value::Bool(_)).then_some(Leaf {
            objects,
            key,
            value,
        })
    }

    /// When the vehicle reported the value, from the innermost ops `Observed` wrapper on the
    /// path; otherwise when the server read it. `NotAFact` for an unknown observation, or for a
    /// wrapper's own `state` or `at`.
    fn freshness(&self, read_at_ms: i64) -> Result<FactFreshness, EvidenceProblem> {
        let mut freshness = FactFreshness::Read { at_ms: read_at_ms };
        for &(object, segment) in &self.objects {
            let state = object.get("state").and_then(Value::as_str);
            if state == Some("unknown") {
                return Err(EvidenceProblem::NotAFact);
            }
            let at_ms = object
                .get("at")
                .and_then(|at| at.get("wall_ms"))
                .and_then(Value::as_i64);
            let observed = matches!(state, Some("fresh" | "stale")) && object.contains_key("value");
            match (observed, at_ms, segment) {
                (true, Some(_), "state" | "at") => return Err(EvidenceProblem::NotAFact),
                (true, Some(at_ms), "value") => {
                    freshness = FactFreshness::Observed {
                        at_ms,
                        stale: state == Some("stale"),
                    };
                }
                _ => {}
            }
        }
        Ok(freshness)
    }

    /// The `sysid` of the nearest object on the path that has a numeric one.
    fn nearest_sysid(&self) -> Option<&'a Value> {
        self.objects
            .iter()
            .rev()
            .find_map(|(object, _)| object.get("sysid").filter(|sysid| is_sysid_value(sysid)))
    }
}

/// An array index as RFC 6901 writes it: digits, no leading zero.
pub(crate) fn array_index(segment: &str) -> Option<usize> {
    let digits = !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit());
    let leading_zero = segment.len() > 1 && segment.starts_with('0');
    (digits && !leading_zero)
        .then(|| segment.parse().ok())
        .flatten()
}

/// Whether a leaf, or a list's length, equals an argument the model gave its call. The route may
/// echo a value the model chose, so such a leaf is not a fact. Values compare as the text the
/// request carried (ASCII case ignored), as numbers, and as instants at whole milliseconds, an
/// integer argument read as Unix milliseconds too. `sysid` arguments are not compared: the
/// vehicle a call is about comes back in every row of it.
///
/// A call given a time-shaped argument that is no canonical instant ("24:00", "30 February", a
/// fourth fraction digit, a bare date) gives no time at all: its route may have normalized the
/// model's text into any time, so no time-shaped leaf of the call is a fact. Neither is a
/// time-shaped leaf that is not canonical itself, in a call given any time.
fn echoes_an_argument(call: &ToolRows, leaf: &Value, key: &str) -> bool {
    let leaf_text = scalar_text(leaf);
    let leaf_number = leaf_text.as_deref().and_then(number);
    let leaf_instant = match leaf {
        Value::String(text) => instant(text),
        Value::Number(n) if is_instant_key(key) => n.as_i64(),
        _ => None,
    };
    let leaf_loose =
        matches!(leaf, Value::String(text) if time_shaped(text) && instant(text).is_none());
    let leaf_is_time = match leaf {
        Value::String(text) => time_shaped(text),
        Value::Number(n) => is_instant_key(key) && n.is_i64(),
        _ => false,
    };
    call.arguments
        .iter()
        .filter(|(name, _)| name.as_str() != "sysid")
        .any(|(_, argument)| {
            let Some(text) = scalar_text(argument) else {
                return false;
            };
            let argument_instant = instant(&text).or_else(|| argument.as_i64());
            leaf_text
                .as_deref()
                .is_some_and(|leaf| leaf.eq_ignore_ascii_case(&text))
                || leaf_number.is_some() && leaf_number == number(&text)
                || leaf_instant.is_some() && leaf_instant == argument_instant
                || leaf_is_time && time_shaped(&text) && (instant(&text).is_none() || leaf_loose)
        })
}

/// A scalar as `tools::uri` sends it.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn number(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// Text that starts like a date or a date-time: `YYYY-MM-DD` with a year of four or more digits,
/// or the basic `YYYYMMDDT`, after any leading white space.
fn time_shaped(text: &str) -> bool {
    let b = text.trim_start().as_bytes();
    let year = b.iter().take_while(|c| c.is_ascii_digit()).count();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|p| p.iter().all(u8::is_ascii_digit));
    let extended = year >= 4
        && b.get(year) == Some(&b'-')
        && digits(year + 1..year + 3)
        && b.get(year + 3) == Some(&b'-')
        && digits(year + 4..year + 6);
    let basic = year == 8 && b.get(8) == Some(&b'T');
    extended || basic
}

/// A time as Unix milliseconds, read by the one function the routes read and write times by, so
/// a route's answer and the argument it came from compare exactly.
fn instant(text: &str) -> Option<i64> {
    simi_http::canonical_instant(text).map(|at| at.unix_ms())
}

/// The card value of a scalar leaf under `key`.
fn value_of(leaf: &Value, key: &str) -> Option<FactValue> {
    Some(match leaf {
        Value::Number(n) => {
            let unit = unit::of_field(key);
            let integer = n
                .as_i64()
                .map(i128::from)
                .or_else(|| n.as_u64().map(i128::from));
            match integer {
                Some(i) if i.unsigned_abs() > u128::from(MAX_SAFE_INTEGER) => {
                    FactValue::BigInteger {
                        digits: n.to_string(),
                        unit,
                    }
                }
                Some(i) if is_instant_key(key) => FactValue::Instant {
                    at_ms: i64::try_from(i).ok()?,
                },
                _ => FactValue::Number {
                    value: n.clone(),
                    unit,
                },
            }
        }
        Value::String(text) => FactValue::Text {
            value: text.clone(),
        },
        Value::Bool(flag) => FactValue::Flag { value: *flag },
        _ => return None,
    })
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod verification_tests;
