//! The evidence of one turn and the check of a model's answer against it.
//!
//! A fact survives only when a row holds the same value under the same source id and field, and
//! the answer then carries the row's value. Prose (the reply, guesses, next checks) survives only
//! when every number and identifier in it is found in the rows.
//!
//! A number in prose must be a JSON number value of some row, sign included, within rounding. A
//! unit written after it must agree with the unit the field's name carries (`alt_m`, `_s`,
//! `_pct`). Seconds may be said in minutes. Source ids and string values add no numbers;
//! identifiers such as `KARI-7` in string values pass by their own rule. Dates and clock times
//! must match a timestamp in a row: "10월 19일~25일" passes because the turn's own period row
//! holds 2026-10-19 and 2026-10-25 when the question named that week.
//!
//! A vehicle's sysid is an identifier, not a quantity. A row's `sysid` (or `sysids`, `*_sysid`)
//! value passes only where the reply points at that vehicle: "3번 기체", "3번기", "3호기",
//! "기체 3", "sysid 3", "vehicle #3". A digit, a decimal point, a counter word, or a unit after
//! "기체 3" makes it a value ("기체 3대", "기체 3.5m"), not a pointer. A number in pointer form that
//! no row's sysid holds fails, whatever else the rows hold.
//!
//! The length of a list a tool returned passes before a counter word or next to a name, when the
//! name is that list's: "기체 2대" for `vehicles`, "임무가 2개" for `missions`, "2 missions".
//!
//! Nothing the operator typed is evidence: not "ARMING_CHECK 0", not "GPS 12개", not the 3 of
//! "3번 기체" when no row names vehicle 3.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};
use utoipa::ToSchema;

use crate::provider::RawAnswer;
use crate::unit::{self, Unit};

/// One row the answer may cite: a source id and the fields read under it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct EvidenceRow {
    pub source_id: String,
    #[schema(value_type = Object)]
    pub fields: Map<String, Value>,
}

/// A fact the rows confirm. `value` is the row's own value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct EvidenceFact {
    pub source_id: String,
    pub field: String,
    #[schema(value_type = Object)]
    pub value: Value,
}

/// A guess that names the rows it rests on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EvidenceGuess {
    pub text: String,
    pub source_ids: Vec<String>,
}

/// Why part of an answer did not survive the check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum EvidenceProblem {
    /// No row has this source id and field.
    NotInEvidence,
    /// The row holds a different value.
    ValueMismatch,
    /// A guess names no source id, or one no row has.
    UnknownSource,
    /// Numbers no row holds, as written.
    UnknownNumbers { numbers: Vec<String> },
    /// Identifiers such as `KARI-12` no row holds.
    UnknownIdentifiers { identifiers: Vec<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnswerPart {
    Fact,
    Guess,
    NextCheck,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DroppedPart {
    pub part: AnswerPart,
    pub problem: EvidenceProblem,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedAnswer {
    pub reply: Option<String>,
    /// Set when the model wrote a reply and the check hid it.
    pub withheld: Option<EvidenceProblem>,
    pub facts: Vec<EvidenceFact>,
    pub guesses: Vec<EvidenceGuess>,
    pub next_checks: Vec<String>,
    pub dropped: Vec<DroppedPart>,
}

static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"([0-9]{4})-([0-9]{2})-([0-9]{2})(?:[T ]([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:\.[0-9]+)?)?(Z|[+-][0-9]{2}:?[0-9]{2})?)?",
    )
    .expect("valid regex")
});
/// A number as written, sign included. Whether a leading `-` is a sign is decided by what comes
/// before it, in [`signed`].
static NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-?[0-9]+(?:\.[0-9]+)?").expect("valid regex"));
/// A list number at the start of a line. Mid-sentence "37." may be a value, so it stays.
static LIST_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*(?:[0-9]{1,2}\.|[0-9]{1,2}\)|\([0-9]{1,2}\))[ \t]")
        .expect("valid regex")
});
/// "10월 19일", "2026년 10월 19일", and ranges "10월 19일~25일", "10월 30일~11월 2일".
static KOREAN_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:([0-9]{4})년\s*)?([0-9]{1,2})월\s*([0-9]{1,2})일(?:\s*[~\-–]\s*(?:([0-9]{1,2})월\s*)?([0-9]{1,2})일)?",
    )
    .expect("valid regex")
});
static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([0-9]{4})년").expect("valid regex"));
static MONTH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([0-9]{1,2})월").expect("valid regex"));
static DAY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([0-9]{1,2})일").expect("valid regex"));
static AGO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:([0-9]+)\s*시간\s*)?(?:([0-9]+)\s*분\s*)?(?:([0-9]+)\s*초\s*)?전")
        .expect("valid regex")
});
static CLOCK_COLON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([0-9]{1,2}):([0-9]{2})(?::([0-9]{2}))?").expect("valid regex"));
static CLOCK_KOREAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([0-9]{1,2})시(?:\s*([0-9]{1,2})분)?(?:\s*([0-9]{1,2})초)?").expect("valid regex")
});
/// A number that points at a vehicle: "3번 기체", "3번기", "2호기", "vehicle #3", "sysid 3",
/// "기체 3". The last forms are checked again for what follows, in [`points_at`].
static POINTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"([0-9]+)\s*(?:번\s*기체|번기|호기)|(?:[Vv]ehicle|[Dd]rone|sysid|SYSID|기체)\s*#?([0-9]+)",
    )
    .expect("valid regex")
});
/// A number between a noun and a counter word: "기체 2대", "임무가 2개", "점검 총 5건".
static COUNTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([가-힣]+|[A-Za-z_]+)\s*(?:(?:총|모두|전부)\s*)?([0-9]+)\s*(?:개|대|건|기)")
        .expect("valid regex")
});
/// Korean nouns a reply counts a list with, and the list-name words each may stand for.
const LIST_NOUNS: &[(&str, &[&str])] = &[
    ("기체", &["vehicle"]),
    ("드론", &["vehicle"]),
    ("비행체", &["vehicle"]),
    ("임무", &["mission"]),
    ("미션", &["mission"]),
    ("점검", &["check"]),
    ("검사", &["check"]),
    ("경보", &["alert"]),
    ("경고", &["alert"]),
    ("알림", &["alert"]),
    ("이벤트", &["event"]),
    ("기록", &["event", "record", "message", "sortie"]),
    ("메시지", &["message"]),
    ("링크", &["link"]),
    ("연결", &["link"]),
    ("펜스", &["fence"]),
    ("지역", &["region"]),
    ("구역", &["region"]),
    ("소티", &["sortie"]),
    ("비행", &["sortie"]),
    ("부품", &["part"]),
    ("설계", &["design"]),
    ("모델", &["model"]),
    ("팀", &["team"]),
    ("현장", &["site"]),
    ("촬영", &["capture"]),
    ("사진", &["capture"]),
    ("파라미터", &["param"]),
    ("포트", &["port"]),
    ("리비전", &["revision"]),
    ("장소", &["place"]),
];
/// A number next to a name: "missions: 2", "2 missions".
static NAMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([A-Za-z_][A-Za-z0-9_]*)\s*:?\s*([0-9]+)|([0-9]+)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .expect("valid regex")
});
static IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z]+-[0-9]+").expect("valid regex"));

/// Fields that hold the operator's own text, not a fact. They feed no prose check, so a reply
/// cannot borrow a number, date, or identifier the operator typed. A fact may still cite them.
const OPERATOR_TEXT: &[(&str, &str)] = &[
    ("turn/screen", "route"),
    ("turn/screen", "device_id"),
    ("turn/screen", "sortie_id"),
];

/// How a span of the text fared against the rows.
enum Verdict {
    /// Not the form the pattern means after all; its numbers are checked one by one later.
    Skip,
    Known,
    Unknown,
}

/// How a known number may be written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Written {
    /// With the unit its field name carries, or none.
    InUnit(Option<Unit>),
    /// Seconds read as minutes. A reply must say "분" to use it, so "2대" never matches 120 s.
    AsMinutes,
}

/// A list a tool returned: its length and its name, the field's for a list in a field and the
/// tool's for a list the tool returned whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListCount {
    pub len: usize,
    pub name: String,
}

struct KnownNumber {
    value: f64,
    written: Written,
}

/// What the rows say, read once per turn.
pub struct Evidence {
    rows: Vec<EvidenceRow>,
    now: OffsetDateTime,
    /// JSON number values only. Strings and source ids add none.
    numbers: Vec<KnownNumber>,
    dates: Vec<Date>,
    /// Wall clocks of the timestamps, in their own offset and in the turn's.
    walls: Vec<Time>,
    instants: Vec<OffsetDateTime>,
    /// Identifiers such as `KARI-7` written in string values.
    identifiers: HashSet<String>,
    /// Sysids the rows hold. They pass only where a reply points at the vehicle.
    targets: Vec<u64>,
    counts: Vec<ListCount>,
}

impl Evidence {
    /// `now` is the turn's local time; "3분 전" is measured from it.
    pub fn new(rows: Vec<EvidenceRow>, now: OffsetDateTime) -> Evidence {
        let mut evidence = Evidence {
            rows: Vec::new(),
            now,
            numbers: Vec::new(),
            dates: Vec::new(),
            walls: Vec::new(),
            instants: Vec::new(),
            identifiers: HashSet::new(),
            targets: Vec::new(),
            counts: Vec::new(),
        };
        for row in &rows {
            for (field, value) in &row.fields {
                if !OPERATOR_TEXT.contains(&(row.source_id.as_str(), field.as_str())) {
                    evidence.read(field, value);
                }
            }
        }
        evidence.rows = rows;
        evidence
    }

    /// Lengths of lists a tool returned. A reply may count with them.
    pub fn allow_counts(&mut self, counts: impl IntoIterator<Item = ListCount>) {
        self.counts.extend(counts);
    }

    /// Whether a list the reply's `noun` names is `len` long.
    fn has_count(&self, len: &str, noun: &str) -> bool {
        let Ok(len) = len.parse::<usize>() else {
            return false;
        };
        let words = list_words(noun);
        self.counts.iter().any(|count| {
            count.len == len
                && count
                    .name
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|part| words.contains(&singular(part)))
        })
    }

    pub fn into_rows(self) -> Vec<EvidenceRow> {
        self.rows
    }

    /// Reads one field's value. Nested values take the unit of their own key.
    fn read(&mut self, field: &str, value: &Value) {
        match value {
            Value::Number(number) if is_sysid(field) => {
                self.targets.extend(number.as_u64());
            }
            Value::Number(number) => {
                let Some(value) = number.as_f64() else {
                    return;
                };
                let unit = unit::of_field(field);
                self.numbers.push(KnownNumber {
                    value,
                    written: Written::InUnit(unit),
                });
                if unit == Some(Unit::Seconds) {
                    self.numbers.push(KnownNumber {
                        value: value / 60.0,
                        written: Written::AsMinutes,
                    });
                }
            }
            Value::String(text) => {
                for caps in TIMESTAMP.captures_iter(text) {
                    self.add_timestamp(&caps);
                }
                self.identifiers
                    .extend(IDENTIFIER.find_iter(text).map(|m| m.as_str().to_owned()));
            }
            Value::Array(items) => {
                for item in items {
                    self.read(field, item);
                }
            }
            Value::Object(fields) => {
                for (field, value) in fields {
                    self.read(field, value);
                }
            }
            Value::Null | Value::Bool(_) => {}
        }
    }

    fn add_timestamp(&mut self, caps: &Captures<'_>) {
        let Some(date) = date_of(&caps[1], &caps[2], &caps[3]) else {
            return;
        };
        self.dates.push(date);
        let Some(clock) = caps.get(4).and_then(|hour| {
            let minute = caps.get(5).map_or("", |m| m.as_str());
            let second = caps.get(6).map_or("0", |m| m.as_str());
            Time::from_hms(
                hour.as_str().parse().ok()?,
                minute.parse().ok()?,
                second.parse().ok()?,
            )
            .ok()
        }) else {
            return;
        };
        self.walls.push(clock);
        let Some(offset) = caps.get(7).and_then(|zone| offset_of(zone.as_str())) else {
            return;
        };
        let instant = PrimitiveDateTime::new(date, clock).assume_offset(offset);
        self.instants.push(instant);
        if let Some(local) = instant.checked_to_offset(self.now.offset()) {
            self.walls.push(local.time());
            self.dates.push(local.date());
        }
    }

    /// Whether a row holds the number `token`, read with the unit written after it in `rest`.
    /// An integer matches within rounding to a whole number, a decimal within its last place.
    fn holds(&self, token: &str, rest: &str) -> bool {
        let Ok(value) = token.parse::<f64>() else {
            return false;
        };
        let places = token
            .split_once('.')
            .map_or(0, |(_, fraction)| fraction.len());
        let tolerance = 0.5 * 10f64.powi(-i32::try_from(places).unwrap_or(i32::MAX)) + 1e-9;
        let said = unit::after_number(rest);
        self.numbers.iter().any(|known| {
            let unit_fits = match (said, known.written) {
                (None, Written::AsMinutes) => false,
                (None, _) | (Some(_), Written::InUnit(None)) => true,
                (Some(said), Written::InUnit(Some(unit))) => said == unit,
                (Some(said), Written::AsMinutes) => said == Unit::Minutes,
            };
            unit_fits && (value - known.value).abs() <= tolerance
        })
    }

    fn has_date(&self, year: Option<i32>, month: u8, day: u8) -> bool {
        self.dates.iter().any(|date| {
            u8::from(date.month()) == month
                && date.day() == day
                && year.is_none_or(|year| date.year() == year)
        })
    }

    fn has_clock(&self, hour: u8, minute: Option<u8>, second: Option<u8>) -> bool {
        self.walls.iter().any(|wall| {
            let twelve = match wall.hour() % 12 {
                0 => 12,
                h => h,
            };
            if hour != wall.hour() && hour != twelve {
                return false;
            }
            let rounded = (wall.minute() + u8::from(wall.second() >= 30)) % 60;
            match (minute, second) {
                (None, _) => true,
                (Some(minute), Some(second)) => (minute, second) == (wall.minute(), wall.second()),
                (Some(minute), None) => minute == wall.minute() || minute == rounded,
            }
        })
    }

    fn has_elapsed(&self, said_s: i64, unit_s: i64) -> bool {
        self.instants.iter().any(|instant| {
            let passed = (self.now - *instant).whole_seconds();
            passed > 0 && (passed - said_s).abs() <= unit_s
        })
    }

    fn has_source(&self, source_id: &str) -> bool {
        self.rows.iter().any(|row| row.source_id == source_id)
    }

    /// The problem with a piece of prose, or `None` when every number and identifier in it is
    /// in the rows.
    pub fn text_problem(&self, text: &str) -> Option<EvidenceProblem> {
        let mut missing = Vec::new();
        let mut unknown_identifiers = Vec::new();
        let text = text.replace('\u{2212}', "-");
        let text = LIST_MARKER.replace_all(&text, " ").into_owned();
        let text = sweep(&text, &IDENTIFIER, &mut Vec::new(), |caps, _| {
            if !self.identifiers.contains(&caps[0]) {
                unknown_identifiers.push(caps[0].to_owned());
            }
            Verdict::Known
        });
        let text = sweep(&text, &TIMESTAMP, &mut missing, |caps, _| {
            let Some(date) = date_of(&caps[1], &caps[2], &caps[3]) else {
                return Verdict::Unknown;
            };
            let date_known = self.has_date(Some(date.year()), u8::from(date.month()), date.day());
            let clock_known = caps.get(4).is_none_or(|hour| {
                self.has_clock(
                    number(hour.as_str()),
                    caps.get(5).map(|m| number(m.as_str())),
                    caps.get(6).map(|m| number(m.as_str())),
                )
            });
            known(date_known && clock_known)
        });
        let text = sweep(&text, &KOREAN_DATE, &mut missing, |caps, _| {
            let year = match caps.get(1).map(|m| m.as_str().parse::<i32>()) {
                None => None,
                Some(Ok(year)) => Some(year),
                Some(Err(_)) => return Verdict::Unknown,
            };
            let month = number(&caps[2]);
            let start = self.has_date(year, month, number(&caps[3]));
            let end = caps.get(5).is_none_or(|day| {
                let end_month = caps.get(4).map_or(month, |m| number(m.as_str()));
                self.has_date(year, end_month, number(day.as_str()))
            });
            known(start && end)
        });
        let text = sweep(&text, &YEAR, &mut missing, |caps, _| {
            let Ok(year) = caps[1].parse::<i32>() else {
                return Verdict::Unknown;
            };
            known(self.dates.iter().any(|date| date.year() == year))
        });
        let text = sweep(&text, &MONTH, &mut missing, |caps, _| {
            let month = number(&caps[1]);
            known(
                self.dates
                    .iter()
                    .any(|date| u8::from(date.month()) == month)
                    || self.holds(&caps[1], ""),
            )
        });
        let text = sweep(&text, &DAY, &mut missing, |caps, _| {
            let day = number(&caps[1]);
            known(self.dates.iter().any(|date| date.day() == day) || self.holds(&caps[1], ""))
        });
        let text = sweep(&text, &AGO, &mut missing, |caps, rest| {
            let parts = [1, 2, 3].map(|i| {
                caps.get(i)
                    .map(|m| m.as_str().parse::<i64>().unwrap_or(i64::MAX))
            });
            if parts.iter().all(Option::is_none) || rest.starts_with(['체', '후', '부']) {
                return Verdict::Skip;
            }
            let [hours, minutes, seconds] = parts;
            let said_s = hours
                .unwrap_or(0)
                .saturating_mul(3600)
                .saturating_add(minutes.unwrap_or(0).saturating_mul(60))
                .saturating_add(seconds.unwrap_or(0));
            // One of the smallest unit said either way, for rounding.
            let unit_s = if seconds.is_some() {
                1
            } else if minutes.is_some() {
                60
            } else {
                3600
            };
            known(self.has_elapsed(said_s, unit_s))
        });
        let text = sweep(&text, &CLOCK_COLON, &mut missing, |caps, rest| {
            if rest.starts_with(|c: char| c.is_ascii_digit() || c == ':') {
                return Verdict::Skip;
            }
            known(self.has_clock(
                number(&caps[1]),
                Some(number(&caps[2])),
                caps.get(3).map(|m| number(m.as_str())),
            ))
        });
        let text = sweep(&text, &CLOCK_KOREAN, &mut missing, |caps, rest| {
            // "3시간" is a length, not a time of day.
            if caps.get(2).is_none() && caps.get(3).is_none() && rest.starts_with('간') {
                return Verdict::Skip;
            }
            known(self.has_clock(
                number(&caps[1]),
                caps.get(2).map(|m| number(m.as_str())),
                caps.get(3).map(|m| number(m.as_str())),
            ))
        });
        let text = sweep(&text, &POINTER, &mut missing, |caps, rest| {
            if caps.get(2).is_some() && !points_at(rest) {
                return Verdict::Skip;
            }
            known(pointer(caps).is_some_and(|sysid| self.targets.contains(&sysid)))
        });
        let text = sweep(&text, &COUNTED, &mut missing, |caps, _| {
            if self.has_count(&caps[2], &caps[1]) {
                Verdict::Known
            } else {
                Verdict::Skip
            }
        });
        let text = sweep(&text, &NAMED, &mut missing, |caps, _| {
            let (name, len) = match (caps.get(1), caps.get(2)) {
                (Some(name), Some(len)) => (name.as_str(), len.as_str()),
                _ => (&caps[4], &caps[3]),
            };
            if self.has_count(len, name) {
                Verdict::Known
            } else {
                Verdict::Skip
            }
        });
        for m in NUMBER.find_iter(&text) {
            let token = signed(&text, m.start(), m.as_str());
            if !self.holds(token, &text[m.end()..]) {
                missing.push(token.to_owned());
            }
        }
        // Digits from other scripts, such as "１２" or "٣٢", cannot be checked, so they fail.
        // Superscripts stay, for "m²".
        let unreadable = |c: char| {
            c.is_numeric() && !c.is_ascii_digit() && !matches!(c, '¹' | '²' | '³' | '⁰'..='⁹')
        };
        missing.extend(
            text.split(|c: char| !unreadable(c))
                .filter(|run| !run.is_empty())
                .map(str::to_owned),
        );
        if !missing.is_empty() {
            missing.sort_by(
                |a, b| match (a.parse::<f64>().ok(), b.parse::<f64>().ok()) {
                    (Some(x), Some(y)) => x.total_cmp(&y),
                    (x, y) => x.is_none().cmp(&y.is_none()).then_with(|| a.cmp(b)),
                },
            );
            missing.dedup();
            return Some(EvidenceProblem::UnknownNumbers { numbers: missing });
        }
        unknown_identifiers.dedup();
        (!unknown_identifiers.is_empty()).then_some(EvidenceProblem::UnknownIdentifiers {
            identifiers: unknown_identifiers,
        })
    }

    fn check_fact(
        &self,
        source_id: &str,
        field: &str,
        value: &Value,
    ) -> Result<EvidenceFact, EvidenceProblem> {
        let stored = self
            .rows
            .iter()
            .rev()
            .filter(|row| row.source_id == source_id)
            .filter_map(|row| row.fields.get(field))
            .collect::<Vec<_>>();
        if stored.is_empty() {
            return Err(EvidenceProblem::NotInEvidence);
        }
        let row_value = stored
            .into_iter()
            .find(|stored| same(stored, value))
            .ok_or(EvidenceProblem::ValueMismatch)?;
        Ok(EvidenceFact {
            source_id: source_id.to_owned(),
            field: field.to_owned(),
            value: row_value.clone(),
        })
    }

    pub fn check(&self, raw: RawAnswer) -> CheckedAnswer {
        let mut dropped = Vec::new();
        let mut drop = |part, problem| dropped.push(DroppedPart { part, problem });
        let mut facts = Vec::new();
        for fact in raw.facts {
            match self.check_fact(&fact.source_id, &fact.field, &fact.value) {
                Ok(fact) => facts.push(fact),
                Err(problem) => drop(AnswerPart::Fact, problem),
            }
        }
        let mut guesses = Vec::new();
        for guess in raw.guesses {
            if guess.source_ids.is_empty() || !guess.source_ids.iter().all(|id| self.has_source(id))
            {
                drop(AnswerPart::Guess, EvidenceProblem::UnknownSource);
            } else if let Some(problem) = self.text_problem(&guess.text) {
                drop(AnswerPart::Guess, problem);
            } else {
                guesses.push(EvidenceGuess {
                    text: guess.text,
                    source_ids: guess.source_ids,
                });
            }
        }
        let mut next_checks = Vec::new();
        for text in raw
            .next_checks
            .into_iter()
            .filter(|text| !text.trim().is_empty())
        {
            match self.text_problem(&text) {
                Some(problem) => drop(AnswerPart::NextCheck, problem),
                None => next_checks.push(text),
            }
        }
        let (reply, withheld) = match raw.reply.filter(|reply| !reply.trim().is_empty()) {
            Some(reply) => match self.text_problem(&reply) {
                Some(problem) => (None, Some(problem)),
                None => (Some(reply), None),
            },
            None => (None, None),
        };
        CheckedAnswer {
            reply,
            withheld,
            facts,
            guesses,
            next_checks,
            dropped,
        }
    }
}

/// The sysid a [`POINTER`] match names.
fn pointer(caps: &Captures<'_>) -> Option<u64> {
    caps.get(1).or_else(|| caps.get(2))?.as_str().parse().ok()
}

/// Whether "기체 3" still points at vehicle 3 given the text after it. A digit, a decimal point,
/// a counter word, or a unit makes the number a value: "기체 3.5m", "기체 3대", "기체 3m".
fn points_at(rest: &str) -> bool {
    let mut chars = rest.chars();
    let decimal = chars.next() == Some('.') && chars.next().is_some_and(|c| c.is_ascii_digit());
    !decimal
        && !rest.starts_with(|c: char| c.is_ascii_digit())
        && !rest.trim_start().starts_with(['개', '대', '건', '기'])
        && unit::after_number(rest).is_none()
}

/// A field that holds a vehicle's sysid.
fn is_sysid(field: &str) -> bool {
    field == "sysid" || field == "sysids" || field.ends_with("_sysid")
}

/// The list-name words a reply's noun may stand for: "기체" or "기체는" for `vehicle`, "missions"
/// for `mission`.
fn list_words(noun: &str) -> Vec<String> {
    if noun.is_ascii() {
        let word = singular(noun);
        return if word.len() >= 3 {
            vec![word]
        } else {
            Vec::new()
        };
    }
    let lookup = |noun: &str| LIST_NOUNS.iter().find(|(word, _)| *word == noun);
    lookup(noun)
        .or_else(|| lookup(noun.strip_suffix(['은', '는', '이', '가', '도'])?))
        .map(|(_, words)| words.iter().map(|&word| word.to_owned()).collect())
        .unwrap_or_default()
}

/// A list-name word in lower case without its plural `s`.
fn singular(word: &str) -> String {
    let word = word.to_ascii_lowercase();
    match word.strip_suffix('s') {
        Some(stem) => stem.to_owned(),
        None => word,
    }
}

fn known(ok: bool) -> Verdict {
    if ok { Verdict::Known } else { Verdict::Unknown }
}

/// A one- or two-digit capture. Larger values cannot be a month, day, or clock part, so they
/// map to a value nothing matches.
fn number(digits: &str) -> u8 {
    digits.parse().unwrap_or(u8::MAX)
}

fn date_of(year: &str, month: &str, day: &str) -> Option<Date> {
    let month = Month::try_from(month.parse::<u8>().ok()?).ok()?;
    Date::from_calendar_date(year.parse().ok()?, month, day.parse().ok()?).ok()
}

fn offset_of(zone: &str) -> Option<UtcOffset> {
    if zone == "Z" {
        return Some(UtcOffset::UTC);
    }
    let sign: i8 = if zone.starts_with('-') { -1 } else { 1 };
    let digits: String = zone.chars().filter(char::is_ascii_digit).collect();
    let hours: i8 = digits.get(..2)?.parse().ok()?;
    let minutes: i8 = digits.get(2..4)?.parse().ok()?;
    UtcOffset::from_hms(sign * hours, sign * minutes, 0).ok()
}

/// Replaces each match of `pattern` the judge accepts or refuses with a space, so its numbers
/// are not checked again. A refused match adds its numbers to `missing`. A match right after a
/// digit or a decimal point is part of a longer number and is left alone.
fn sweep(
    text: &str,
    pattern: &Regex,
    missing: &mut Vec<String>,
    mut judge: impl FnMut(&Captures<'_>, &str) -> Verdict,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for caps in pattern.captures_iter(text) {
        let whole = caps.get(0).expect("whole match");
        let glued = text[..whole.start()]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_digit() || c == '.');
        if glued {
            continue;
        }
        match judge(&caps, &text[whole.end()..]) {
            Verdict::Skip => continue,
            Verdict::Known => {}
            Verdict::Unknown => missing.extend(
                NUMBER
                    .find_iter(whole.as_str())
                    .map(|m| signed(whole.as_str(), m.start(), m.as_str()).to_owned()),
            ),
        }
        out.push_str(&text[last..whole.start()]);
        out.push(' ');
        last = whole.end();
    }
    out.push_str(&text[last..]);
    out
}

/// `token` without its `-` when the dash joins two words or numbers, as in "10-12", rather than
/// signing the number.
fn signed<'a>(text: &str, start: usize, token: &'a str) -> &'a str {
    match token.strip_prefix('-') {
        Some(unsigned)
            if text[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric) =>
        {
            unsigned
        }
        _ => token,
    }
}

/// Equal as JSON values, with numbers compared by value and booleans never equal to numbers.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| same(a, b)))
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::macros::datetime;

    use super::*;

    fn evidence(rows: Value) -> Evidence {
        let rows = serde_json::from_value(rows).unwrap();
        Evidence::new(rows, datetime!(2026-10-28 14:03:00 +09:00))
    }

    fn numbers(problem: Option<EvidenceProblem>) -> Vec<String> {
        match problem {
            None => Vec::new(),
            Some(EvidenceProblem::UnknownNumbers { numbers }) => numbers,
            Some(other) => panic!("{other:?}"),
        }
    }

    #[test]
    fn times_are_checked_against_the_rows_in_the_turns_offset() {
        let evidence = evidence(json!([
            { "source_id": "turn/now", "fields": { "now": "2026-10-28T14:03:00+09:00" } },
            { "source_id": "vehicle/3", "fields": { "seen_at": "2026-10-28T05:02:28Z", "battery": 81.5 } },
        ]));
        assert!(
            numbers(evidence.text_problem("마지막 수신은 14시 2분, 32초 전입니다.")).is_empty()
        );
        assert!(numbers(evidence.text_problem("마지막 수신은 오후 2:02:28입니다.")).is_empty());
        assert_eq!(
            numbers(evidence.text_problem("배터리 81.5%, 4시간 비행 가능")),
            ["4"]
        );
        assert_eq!(
            numbers(evidence.text_problem("5분 전에 받았습니다.")),
            ["5"]
        );
        assert_eq!(numbers(evidence.text_problem("15시에 받았습니다.")), ["15"]);
        assert!(numbers(evidence.text_problem("2026-10-28에 받았습니다.")).is_empty());
        assert_eq!(
            numbers(evidence.text_problem("2026-10-27에 받았습니다.")),
            ["10", "27", "2026"]
        );
    }

    #[test]
    fn list_numbers_and_known_identifiers_pass() {
        let evidence = evidence(json!([
            { "source_id": "mission/KARI-7", "fields": { "name": "KARI-7", "legs": 12 } },
        ]));
        assert_eq!(evidence.text_problem("1. KARI-7 임무\n2. 구간 12개"), None);
        assert_eq!(
            evidence.text_problem("KARI-8 임무"),
            Some(EvidenceProblem::UnknownIdentifiers {
                identifiers: vec!["KARI-8".to_owned()]
            })
        );
        assert_eq!(
            evidence.text_problem("SITE-x KARI-7"),
            None,
            "an identifier needs digits after the dash"
        );
    }

    #[test]
    fn operator_text_is_never_evidence_and_never_panics() {
        let odd = evidence(json!([
            { "source_id": "turn/screen", "fields": { "route": "/m/１２", "device_id": "٣٢", "sortie_id": "s-١" } },
            { "source_id": "log/1", "fields": { "at": "9999-12-31T23:59:59Z" } },
        ]));
        assert!(odd.text_problem("１２번 기체").is_some());
        assert!(odd.text_problem("٣٢").is_some());
        assert_eq!(odd.text_problem("9999-12-31에 기록됐습니다."), None);

        let typed = evidence(json!([
            { "source_id": "turn/screen", "fields": {
                "route": "/m/KARI-9", "device_id": "KARI-8", "sortie_id": "2026-10-01-a",
            } },
        ]));
        assert!(typed.text_problem("KARI-8").is_some());
        assert!(typed.text_problem("KARI-9").is_some());
        assert!(typed.text_problem("10월 1일").is_some());
    }

    #[test]
    fn a_sysid_passes_only_where_the_reply_points_at_that_vehicle() {
        let evidence = evidence(json!([
            { "source_id": "ops_list_vehicles#1/vehicles/0", "fields": { "sysid": 3, "satellites": 5 } },
            { "source_id": "fleet_list_teams#2/teams/0", "fields": { "sysids": [7] } },
        ]));
        for text in [
            "3번 기체는 정상입니다.",
            "3번기",
            "3호기",
            "기체 3",
            "sysid 3",
            "vehicle #3",
            "기체 7",
            "위성 5개",
            "문제는 기체 3.",
        ] {
            assert_eq!(evidence.text_problem(text), None, "{text}");
        }
        let cases: [(&str, &[&str]); 9] = [
            ("GPS가 3번 끊겼습니다.", &["3"]),
            ("오늘 3번 비행했습니다.", &["3"]),
            ("3호기는 3번 모드입니다.", &["3"]),
            ("기체 3대가 비행 중입니다.", &["3"]),
            ("기체 3.5m", &["3.5"]),
            ("기체 3m 상승", &["3"]),
            ("값은 3입니다", &["3"]),
            ("4번 기체", &["4"]),
            ("기체 5", &["5"]),
        ];
        for (text, unknown) in cases {
            assert_eq!(numbers(evidence.text_problem(text)), unknown, "{text}");
        }
    }

    #[test]
    fn a_list_length_passes_only_next_to_that_lists_name() {
        let mut evidence = evidence(json!([]));
        evidence.allow_counts([
            ListCount {
                len: 5,
                name: "checks".to_owned(),
            },
            ListCount {
                len: 2,
                name: "missions".to_owned(),
            },
            ListCount {
                len: 3,
                name: "fleet_list_vehicles".to_owned(),
            },
        ]);
        for text in [
            "점검 5개",
            "점검이 5건",
            "기체 3대",
            "기체는 총 3대",
            "임무가 2개",
            "missions: 2",
            "2 Missions",
            "3 vehicles",
        ] {
            assert_eq!(evidence.text_problem(text), None, "{text}");
        }
        let cases: [(&str, &[&str]); 9] = [
            ("값은 5입니다", &["5"]),
            ("5분 걸립니다", &["5"]),
            ("GPS 위성 3개", &["3"]),
            ("2개월 전", &["2"]),
            ("4 대비", &["4"]),
            ("기체 2대", &["2"]),
            ("vehicles: 2", &["2"]),
            ("5 기체", &["5"]),
            ("점검 6개", &["6"]),
        ];
        for (text, unknown) in cases {
            assert_eq!(numbers(evidence.text_problem(text)), unknown, "{text}");
        }
    }

    #[test]
    fn numbers_come_only_from_number_values_in_their_units() {
        let evidence = evidence(json!([
            { "source_id": "vehicle/3", "fields": {
                "battery": 81.5, "alt_m": 120, "name": "KARI-7", "flight_time_s": 90,
            } },
            { "source_id": "turn/screen", "fields": { "route": "/gcs/vehicles/44" } },
        ]));
        let cases = [
            ("3대", false),
            ("7분", false),
            ("2대", false),
            ("1대", false),
            ("고도 120km", false),
            ("고도 -120m", false),
            ("44번 기체", false),
            ("1.5", false),
            ("90m", false),
            ("KARI-7 고도 120m", true),
            ("고도 120 m, 배터리 81.5%", true),
            ("배터리 82%", true),
            ("면적 120m²", true),
            ("비행 90초, 1.5분", true),
        ];
        for (text, passes) in cases {
            assert_eq!(
                evidence.text_problem(text).is_none(),
                passes,
                "{text}: {:?}",
                evidence.text_problem(text)
            );
        }
    }
}
