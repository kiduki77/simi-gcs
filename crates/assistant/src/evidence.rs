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
//! A vehicle is named only by the token `{{vehicle:N}}`, never by plain text. The token passes
//! when a row's `sysid` (or `sysids`, `*_sysid`) holds N, the screen's own vehicle included, and
//! the operator then reads "N번 기체". Plain text cannot name a vehicle because Korean writes a
//! vehicle and a count the same way: "3번" is "number 3" and "3 times", "기체 3번" is "vehicle 3"
//! and "the vehicle, 3 times". So once the tokens are rendered, every number left is a value,
//! "3번 기체" and "3호기" included, and passes only as a number some row holds.
//!
//! The length of a list a tool returned passes before a counter word or next to a name, when the
//! name is that list's: "기체 2대" for `vehicles`, "임무가 2개" for `missions`, "2 missions".
//!
//! Number words before a counter ("세 번", "두 대", "three times") are numbers too, checked as
//! digits. Only "한번", the adverb "once, just", is not a count.
//!
//! Nothing the operator typed is evidence: not "ARMING_CHECK 0", not "GPS 12개", not the 3 of
//! "최근 3일".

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
    /// `{{...}}` tokens, as written inside the braces, that name no vehicle a row of this turn
    /// holds, or are not `vehicle:N`.
    UnknownVehicles { vehicles: Vec<String> },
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
/// A token in double braces. Only `{{vehicle:N}}` is one the server renders.
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([^{}]*)\}\}").expect("valid regex"));
static VEHICLE_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*vehicle\s*:\s*([0-9]{1,3})\s*$").expect("valid regex"));
/// A Korean native numeral before a counter: "세 번", "두 대", "다섯 개", "세 번째".
static KOREAN_COUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(열한|열두|열세|열네|다섯|여섯|일곱|여덟|아홉|스무|스물|한|두|세|네|열)(\s*)(번째|번|회|차례|개월|개|건|명|시간|가지|군데|대|기|차|분|초|달|주|곳|장)",
    )
    .expect("valid regex")
});
/// Counters a numeral may be written glued to. Glued to the others it is a word: "세대",
/// "세기", "열차".
const GLUED_COUNTERS: &[&str] = &[
    "번째", "번", "회", "차례", "개월", "개", "건", "명", "시간", "가지", "군데",
];
const KOREAN_NUMERALS: &[(&str, u32)] = &[
    ("한", 1),
    ("두", 2),
    ("세", 3),
    ("네", 4),
    ("다섯", 5),
    ("여섯", 6),
    ("일곱", 7),
    ("여덟", 8),
    ("아홉", 9),
    ("열", 10),
    ("열한", 11),
    ("열두", 12),
    ("열세", 13),
    ("열네", 14),
    ("스무", 20),
    ("스물", 20),
];
static ENGLISH_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen|twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety|hundred)\b",
    )
    .expect("valid regex")
});
const ENGLISH_NUMBERS: &[(&str, u32)] = &[
    ("one", 1),
    ("two", 2),
    ("three", 3),
    ("four", 4),
    ("five", 5),
    ("six", 6),
    ("seven", 7),
    ("eight", 8),
    ("nine", 9),
    ("ten", 10),
    ("eleven", 11),
    ("twelve", 12),
    ("thirteen", 13),
    ("fourteen", 14),
    ("fifteen", 15),
    ("sixteen", 16),
    ("seventeen", 17),
    ("eighteen", 18),
    ("nineteen", 19),
    ("twenty", 20),
    ("thirty", 30),
    ("forty", 40),
    ("fifty", 50),
    ("sixty", 60),
    ("seventy", 70),
    ("eighty", 80),
    ("ninety", 90),
    ("hundred", 100),
];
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
/// A number next to a name: "missions: 2", "missions 2", "2 missions". A singular name before
/// the number, "vehicle 2", reads as a vehicle, not a count, so it needs the colon.
static NAMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"([A-Za-z_][A-Za-z0-9_]*)\s*:\s*([0-9]+)|([A-Za-z_][A-Za-z0-9_]*[Ss])\s+([0-9]+)|([0-9]+)\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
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

/// A list a tool returned: its length and its noun, the last word of the field's name for a
/// list in a field and of the tool's name for a list the tool returned whole (`vehicles` for
/// `fleet_list_vehicles`).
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
    /// Sysids the rows hold: the vehicles a `{{vehicle:N}}` token may name.
    vehicles: Vec<u64>,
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
            vehicles: Vec::new(),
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
        self.counts
            .iter()
            .any(|count| count.len == len && words.contains(&singular(&count.name)))
    }

    pub fn into_rows(self) -> Vec<EvidenceRow> {
        self.rows
    }

    /// Reads one field's value. Nested values take the unit of their own key.
    fn read(&mut self, field: &str, value: &Value) {
        match value {
            Value::Number(number) if is_sysid(field) => {
                self.vehicles.extend(number.as_u64());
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

    /// A piece of prose as the operator reads it, with each `{{vehicle:N}}` shown as "N번 기체",
    /// or why it does not survive: a token that names no vehicle a row holds, or a number or
    /// identifier left in the text that no row holds.
    pub fn prose(&self, text: &str) -> Result<String, EvidenceProblem> {
        let mut shown = String::with_capacity(text.len());
        let mut left = String::with_capacity(text.len());
        let mut unknown = Vec::new();
        let mut last = 0;
        for caps in TOKEN.captures_iter(text) {
            let whole = caps.get(0).expect("whole match");
            shown.push_str(&text[last..whole.start()]);
            left.push_str(&text[last..whole.start()]);
            last = whole.end();
            let sysid = VEHICLE_TOKEN
                .captures(&caps[1])
                .and_then(|inner| inner[1].parse::<u64>().ok())
                .filter(|sysid| self.vehicles.contains(sysid));
            match sysid {
                Some(sysid) => shown.push_str(&format!("{sysid}번 기체")),
                None => unknown.push(caps[1].trim().to_owned()),
            }
            left.push(' ');
        }
        shown.push_str(&text[last..]);
        left.push_str(&text[last..]);
        if !unknown.is_empty() {
            unknown.dedup();
            return Err(EvidenceProblem::UnknownVehicles { vehicles: unknown });
        }
        match self.text_problem(&left) {
            Some(problem) => Err(problem),
            None => Ok(shown),
        }
    }

    /// The problem with plain prose, or `None` when every number and identifier in it is in the
    /// rows. Nothing in plain prose names a vehicle.
    pub fn text_problem(&self, text: &str) -> Option<EvidenceProblem> {
        let mut missing = Vec::new();
        let mut unknown_identifiers = Vec::new();
        let text = text.replace('\u{2212}', "-");
        let text = number_words_as_digits(&text);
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
        let text = sweep(&text, &COUNTED, &mut missing, |caps, rest| {
            // "2개월" is months and "4 대비" is "compared with 4", not counts.
            if !rest.starts_with(['월', '비']) && self.has_count(&caps[2], &caps[1]) {
                Verdict::Known
            } else {
                Verdict::Skip
            }
        });
        let text = sweep(&text, &NAMED, &mut missing, |caps, _| {
            let (name, len) = match (caps.get(1), caps.get(3)) {
                (Some(name), _) => (name.as_str(), &caps[2]),
                (None, Some(name)) => (name.as_str(), &caps[4]),
                (None, None) => (&caps[6], &caps[5]),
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
            } else {
                match self.prose(&guess.text) {
                    Ok(text) => guesses.push(EvidenceGuess {
                        text,
                        source_ids: guess.source_ids,
                    }),
                    Err(problem) => drop(AnswerPart::Guess, problem),
                }
            }
        }
        let mut next_checks = Vec::new();
        for text in raw
            .next_checks
            .into_iter()
            .filter(|text| !text.trim().is_empty())
        {
            match self.prose(&text) {
                Ok(text) => next_checks.push(text),
                Err(problem) => drop(AnswerPart::NextCheck, problem),
            }
        }
        let (reply, withheld) = match raw.reply.filter(|reply| !reply.trim().is_empty()) {
            Some(reply) => match self.prose(&reply) {
                Ok(shown) => (Some(shown), None),
                Err(problem) => (None, Some(problem)),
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

/// `text` with each number word written in digits: "세 번" as "3 번", "vehicle three" as
/// "vehicle 3". A Korean numeral counts only before a counter and after no other syllable, so
/// "세대" and "가세" stay words, and so does "한번".
fn number_words_as_digits(text: &str) -> String {
    let korean = rewrite(text, &KOREAN_COUNT, |caps, before, after| {
        let (numeral, gap, counter) = (&caps[1], &caps[2], &caps[3]);
        let glued = gap.is_empty();
        let word = before.chars().next_back().is_some_and(is_hangul)
            || (glued && !GLUED_COUNTERS.contains(&counter))
            || (glued && numeral == "한" && counter == "번")
            || (counter == "대" && after.starts_with('비'));
        if word {
            return None;
        }
        let value = KOREAN_NUMERALS.iter().find(|(word, _)| *word == numeral)?.1;
        Some(format!("{value} {counter}"))
    });
    rewrite(&korean, &ENGLISH_NUMBER, |caps, _, _| {
        let word = caps[1].to_ascii_lowercase();
        let value = ENGLISH_NUMBERS.iter().find(|(name, _)| *name == word)?.1;
        Some(value.to_string())
    })
}

/// `text` with each match of `pattern` replaced by what `with` returns for it, given the text
/// before and after the match; `None` keeps the match.
fn rewrite(
    text: &str,
    pattern: &Regex,
    mut with: impl FnMut(&Captures<'_>, &str, &str) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for caps in pattern.captures_iter(text) {
        let whole = caps.get(0).expect("whole match");
        if let Some(replacement) = with(&caps, &text[..whole.start()], &text[whole.end()..]) {
            out.push_str(&text[last..whole.start()]);
            out.push_str(&replacement);
            last = whole.end();
        }
    }
    out.push_str(&text[last..]);
    out
}

fn is_hangul(c: char) -> bool {
    ('가'..='힣').contains(&c)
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
    fn a_vehicle_is_named_only_by_a_token_for_a_sysid_a_row_holds() {
        let evidence = evidence(json!([
            { "source_id": "ops_list_vehicles#1/vehicles/0", "fields": { "sysid": 3, "satellites": 5 } },
            { "source_id": "fleet_list_teams#2/teams/0", "fields": { "sysids": [7] } },
        ]));
        assert_eq!(
            evidence.prose("{{vehicle:3}}는 정상, {{ vehicle : 7 }}은 대기, 위성 5개."),
            Ok("3번 기체는 정상, 7번 기체은 대기, 위성 5개.".to_owned())
        );
        for (text, vehicles) in [
            ("{{vehicle:4}}", vec!["vehicle:4"]),
            (
                "{{vehicle:3}} {{vehicle:9}} {{drone:3}}",
                vec!["vehicle:9", "drone:3"],
            ),
            ("{{vehicle:3.5}}", vec!["vehicle:3.5"]),
            ("{{}}", vec![""]),
        ] {
            assert_eq!(
                evidence.prose(text),
                Err(EvidenceProblem::UnknownVehicles {
                    vehicles: vehicles.into_iter().map(str::to_owned).collect()
                }),
                "{text}"
            );
        }
        for text in [
            "3번 기체는 정상입니다.",
            "3번기",
            "3호기",
            "기체 3",
            "sysid 3",
            "vehicle #3",
            "기체 7",
            "기체 3번 이륙했습니다.",
            "{{vehicle:3}} 고도 3m",
            "{{vehicle:3}}3",
        ] {
            assert_eq!(numbers(evidence.text_problem(text)).len(), 1, "{text}");
            assert!(evidence.prose(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_screens_vehicle_may_be_named_by_token() {
        let screen = evidence(json!([
            { "source_id": "turn/screen", "fields": { "route": "/gcs/ops", "sysid": 3 } },
        ]));
        assert_eq!(
            screen.prose("{{vehicle:3}}를 보고 있습니다."),
            Ok("3번 기체를 보고 있습니다.".to_owned())
        );
        for text in [
            "3번 기체",
            "기체 3번 이륙했습니다.",
            "기체 3회 비행",
            "sysid 3",
            "값은 3입니다",
            "기체 3대",
            "3호기 고도 3m",
        ] {
            assert!(screen.prose(text).is_err(), "{text}");
        }
        let param = evidence(json!([
            { "source_id": "ops_get_vehicle#1", "fields": { "sysid": 3 } },
            { "source_id": "fleet_get_params#2", "fields": { "name": "FS_THR_ENABLE", "value": 1 } },
        ]));
        assert_eq!(
            param.prose("{{vehicle:3}}의 FS_THR_ENABLE은 1입니다."),
            Ok("3번 기체의 FS_THR_ENABLE은 1입니다.".to_owned())
        );
        for text in [
            "FS_THR_ENABLE 3",
            "기체 3의 FS_THR_ENABLE은 1",
            "기체 3의 FS_THR_ENABLE은 기체 3",
            "FS_THR_ENABLE 값은 sysid 3",
            "파라미터 값: 기체 3",
        ] {
            assert!(param.prose(text).is_err(), "{text}");
        }
    }

    /// The verifier's probe: a row holds sysid 3, and the vehicle list is 3 long. Every 3 that
    /// is not a count next to the vehicle list's name is withheld.
    #[test]
    fn plain_text_pointers_are_values_and_values_need_rows() {
        let mut ev = evidence(json!([
            { "source_id": "ops_get_vehicle#1", "fields": { "sysid": 3, "alt_m": 12.5, "satellites": 9 } },
        ]));
        ev.allow_counts([
            ListCount {
                len: 3,
                name: "vehicles".to_owned(),
            },
            ListCount {
                len: 2,
                name: "missions".to_owned(),
            },
        ]);
        for text in [
            "기체 3번 이륙했습니다.",
            "기체 3회 비행했습니다.",
            "기체 3차 비행",
            "기체 3번째 비행",
            "drone 3 times lost GPS",
            "vehicle 3 sorties",
            "GPS 신호를 3번기다렸습니다",
            "기체 3 상태 3",
            "3번 기체 고도 3m",
            "기체 3 이상 비행 중",
            "3 번 기체",
            "３번 기체",
            "No.3",
            "#3 기체",
            "vehicle three",
            "세 번째 기체",
            "GPS가 세 번 끊겼습니다",
            "vehicle3",
            "drone3",
            "sysid: 3",
            "기체 3도 정상",
            "기체 3 명",
            "기체 3 시간 비행",
            "기체 3 회",
            "기체 #3번 비행",
            "SYSID 3",
            "임무 2개월 전",
            "임무 2개월 전에 등록",
            "기체 3대비",
            "list 3",
            "fleet 3",
            "Fleet: 3",
            "3 fleets",
            "기체들 3대",
            "기체 중 3대",
            "2 Missionss",
        ] {
            assert!(ev.prose(text).is_err(), "{text}: {:?}", ev.prose(text));
        }
        for text in [
            "기체가 3대",
            "기체도 3대",
            "드론 3대",
            "비행체 3대",
            "3 vehicle",
            "VEHICLES: 3",
            "기체 3기",
            "기체 3건",
            "임무 2기",
            "임무 총 2개",
            "임무는 모두 2개",
            "missions 2",
            "mission: 2",
            "기체 세 대",
            "{{vehicle:3}} 고도 12.5m, 위성 9개",
        ] {
            assert!(ev.prose(text).is_ok(), "{text}: {:?}", ev.prose(text));
        }
    }

    #[test]
    fn number_words_before_a_counter_are_numbers() {
        let ev = evidence(json!([
            { "source_id": "vehicle/3", "fields": { "gps_losses": 2 } },
        ]));
        for text in [
            "GPS가 세 번 끊겼습니다.",
            "GPS가 세번 끊겼습니다.",
            "세 번째 기체",
            "다섯 개",
            "열한 번",
            "vehicle three",
            "three times",
            "Three vehicles",
        ] {
            assert!(ev.prose(text).is_err(), "{text}");
        }
        for text in [
            "GPS가 두 번 끊겼습니다.",
            "two times",
            "한번 확인해 보세요.",
            "다음 세대 기체입니다.",
            "가세 번",
            "네, 확인했습니다.",
            "someone",
        ] {
            assert!(ev.prose(text).is_ok(), "{text}: {:?}", ev.prose(text));
        }
        assert_eq!(
            ev.prose("한 번 더 보세요."),
            Err(EvidenceProblem::UnknownNumbers {
                numbers: vec!["1".to_owned()]
            }),
            "spaced, 한 번 is once"
        );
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
                name: "vehicles".to_owned(),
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
        let cases: [(&str, &[&str]); 14] = [
            ("fleet 3", &["3"]),
            ("list 3", &["3"]),
            ("vehicle 3", &["3"]),
            ("2개월 전에 임무 2개", &["2"]),
            ("기체 3대비", &["3"]),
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
