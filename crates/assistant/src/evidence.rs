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
//! Prose is plain text, shown verbatim and never rendered as Markdown or HTML. The operator reads
//! glyphs, so the model's text is first folded (NFKC, every line break as `\n`) and may then hold
//! only a closed set of characters: Hangul syllables, ASCII letters and digits, space, line break,
//! the punctuation in [`PUNCTUATION`] and the unit signs `°`, `²` and `³`. Anything else withholds
//! it, so no look-alike digit, invisible character, jamo or markup reaches the operator however
//! it is spelled. Every check runs on the folded text, and that text is what the operator sees. A
//! number written in groups ("1,000") is read as one, and so is a Korean magnitude after digits
//! ("1만" is 10000, "1만5천" is 15000) or k, K and M with no unit after them ("5k" is 5000). Digits
//! that touch letters are withheld unless the letters are a unit ("22.8V"), since "1O" and "7l"
//! read as other numbers.
//!
//! A vehicle is named only by the token `{{vehicle:N}}`, never by plain text. The token passes
//! when N is a vehicle this GCS knows, registered or on a link now, and the operator then reads
//! "N번 기체". A row's `sysid` proves nothing: a tool may echo the sysid it was asked about, so
//! sysid fields are neither vehicles nor numbers. Whether the turn read anything about N is not
//! asked either; what the reply says about N is checked as every other claim is. A token must
//! stand on its own: at the start, after an opening mark, or after white space that does not end
//! a bare number, and with no digit after it, so the rendered number cannot join its neighbour
//! ("1{{vehicle:3}}" would read "13번 기체").
//!
//! Plain text cannot name a vehicle because Korean writes a vehicle and a count the same way:
//! "3번" is "number 3" and "3 times", "기체 3번" is "vehicle 3" and "the vehicle, 3 times". A
//! number next to a vehicle noun, on either side ("3번 기체", "기체 3", "3호기", "vehicle 3"),
//! withholds the text whatever its number, since some unrelated row may hold it, unless a counter
//! follows the number ("기체 3대"). So does "3번" with a particle and no noun ("3번은"). Once the
//! tokens are taken out, every number left is a value and passes only as a number some row
//! holds.
//!
//! The length of a list a tool returned passes before a counter word or next to a name, when the
//! name is that list's: "기체 2대" for `vehicles`, "임무가 2개" for `missions`, "2 missions".
//!
//! Number words are numbers too, checked as digits: before a counter ("세 번", "스물세 개",
//! "두 배", "다섯 시 반"), on their own ("하나", "둘이", "셋째"), before a list's noun ("두
//! 기체"), Sino-Korean with 십, 백 or 천 or before a counter ("칠십칠", "육 개"), and in English
//! ("three", "twice", "third", "dozen"). A glued "한번" is the adverb "just" only when the verb
//! right after it asks or offers ("한번 확인해 보세요", "한번 살펴보겠습니다"); anywhere else it
//! is a count. "한 번도" is "never" and "첫 번째로" is "first of all". "3시 방향" is a bearing, a
//! value, not a time of day.
//!
//! Nothing the operator typed is evidence: not "ARMING_CHECK 0", not "GPS 12개", not the 3 of
//! "최근 3일".

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use regex::{Captures, Match, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};
use unicode_normalization::UnicodeNormalization;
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
    /// Plain text, shown verbatim and never rendered as Markdown or HTML.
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
    /// Tokens that name no vehicle: `vehicle:N` for a sysid this GCS does not know, and
    /// `invalid_token` for one that is not `vehicle:N`, touches a letter or number, or leaves a
    /// brace over. Nothing else the model wrote inside braces is sent.
    UnknownVehicles { vehicles: Vec<String> },
    /// Characters outside the closed set prose may hold, as `U+202E`, after the compatibility
    /// fold: anything but Hangul syllables, ASCII letters and digits, space, line break, the
    /// punctuation `. , ! ? : ; ( ) [ ] ' " % / - + _ ~`, token braces, `°`, and `²` or `³`
    /// after a letter.
    UnsupportedCharacters { characters: Vec<String> },
    /// Plain text that names a vehicle, which only a token may do: a number next to a vehicle
    /// noun ("3번 기체", "기체 3", "3호기", "vehicle 3") or "3번" with a particle.
    PlainVehicleName,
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
        r"(?:([0-9]{4})년\s*)?([0-9]{1,2})월\s*([0-9]{1,2})일(?:\s*[~-]\s*(?:([0-9]{1,2})월\s*)?([0-9]{1,2})일)?",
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
/// "3시 반", half past: read as "3시 30분".
static HALF_PAST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([0-9]{1,2})시\s*반").expect("valid regex"));
/// A token in double braces. Only `{{vehicle:N}}` is one the server renders.
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([^{}]*)\}\}").expect("valid regex"));
static VEHICLE_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*vehicle\s*:\s*([0-9]{1,3})\s*$").expect("valid regex"));
/// How a rejected token is reported when it is not `vehicle:N` or does not stand on its own, so
/// nothing the model wrote inside braces reaches the client.
pub(crate) const INVALID_TOKEN: &str = "invalid_token";
/// Particles a model may write after "기체" in the form for a final consonant, and the form
/// "N번 기체" takes. Each but 으로 counts only as a whole word, so "이상" stays.
const VOWEL_PARTICLES: &[(&str, &str)] = &[
    ("은커녕", "는커녕"),
    ("이랑", "랑"),
    ("이나", "나"),
    ("으로", "로"),
    ("은", "는"),
    ("이", "가"),
    ("을", "를"),
    ("과", "와"),
];
/// Marks that may close around a token before its particle: `({{vehicle:3}})는`.
const CLOSING_MARKS: &[char] = &['"', '\'', ')', ']'];
/// Marks that open a phrase, after which a token stands on its own.
const OPENING_MARKS: &[char] = &['"', '\'', '(', '['];
/// Punctuation prose may hold besides Hangul syllables, ASCII letters and digits, space and line
/// break. `_` is for parameter names such as `FS_THR_ENABLE` and `~` for ranges ("19일~25일").
/// The braces must then form a token. Everything else withholds the text: `&` (entities), `<`
/// (tags), `*` and backticks, `#` and `=`, and every mark outside ASCII.
const PUNCTUATION: &[char] = &[
    '.', ',', '!', '?', ':', ';', '(', ')', '[', ']', '\'', '"', '%', '/', '-', '+', '_', '~', '{',
    '}', '°',
];
/// Powers kept out of the compatibility fold, which would make "m²" read "m2". They pass only
/// after a letter, since "1²" reads as 12.
const POWERS: &[char] = &['²', '³'];
/// Unit signs folded to letters and a kept power: "㎡" as "m²", not the "m2" of NFKC.
const SQUARED_UNITS: &[(char, &str)] = &[
    ('㎟', "mm²"),
    ('㎠', "cm²"),
    ('㎡', "m²"),
    ('㎢', "km²"),
    ('㎣', "mm³"),
    ('㎤', "cm³"),
    ('㎥', "m³"),
    ('㎦', "km³"),
];
/// Korean nouns for a vehicle. A number next to one names a vehicle.
const VEHICLE_NOUNS: &str = "기체|드론|비행체|비행기|항공기|멀티콥터";
/// A number before a vehicle noun: "3번 기체", "3번째 드론", "3호 기체", "77번 UAV", "77 기체",
/// "3번기", "3호기", "III호기".
static NUMBER_THEN_VEHICLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:^|[^A-Za-z0-9.])(?:[0-9]+\s*(?:번째|번|호)\s*(?:{VEHICLE_NOUNS}|(?i:uav|vehicle|drone))|(?:[0-9]+|(?i:[ivx]+))\s*(?:번기|호기)|[0-9]+\s*(?:{VEHICLE_NOUNS}))"
    ))
    .expect("valid regex")
});
/// A vehicle noun before a number: "기체 3", "기체 77은", "기체번호 77", "드론 77번은",
/// "sysid가 77", "UAV77", "Vehicle-77", "ID 77", "No 77". The number, group 1, names a vehicle
/// unless a counter or a unit follows it ("기체 3대", "기체 35m").
static VEHICLE_THEN_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:(?:{VEHICLE_NOUNS}|호기)\s*(?:번호)?\s*(?:은|는|이|가)?\s*(?:번호)?|\b(?i:vehicle|drone|uav|sysid|sys|id)\s*(?:은|는|이|가)?\s*[:\-]?|\b(?:No|NO)\.?)\s*([0-9]+(?:\.[0-9]+)?)"
    ))
    .expect("valid regex")
});
/// "3번" with a particle and no noun after it, a name: "77번은 정상입니다". The particle must end
/// the word, so "3번이나" stays a count.
static NUMBER_WITH_PARTICLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^A-Za-z0-9.])[0-9]+\s*번(?:은|는|이|가|을|를|의|에서|에게|에)")
        .expect("valid regex")
});
/// The same with a Sino-Korean numeral glued to 번 or 호: "삼호기", "삼번 기체". "이번 기체" is
/// "this vehicle".
static SINO_VEHICLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:^|[^가-힣])([일이삼사오육칠팔구십백천]+)\s*(?:번\s*(?:{VEHICLE_NOUNS})|번기|호기)"
    ))
    .expect("valid regex")
});
/// Counters and units after a number that make it a count or a measure, not a name: "기체 3대",
/// "기체 3회", "기체 35m". 도 is left out: "기체 3도 정상" is "vehicle 3 too".
const COUNTERS: &[&str] = &[
    "개월",
    "대",
    "개",
    "기",
    "건",
    "회",
    "차",
    "명",
    "시간",
    "분",
    "초",
    "일",
    "층",
    "배",
    "바퀴",
    "가지",
    "군데",
    "곳",
    "퍼센트",
    "프로",
    "킬로미터",
    "미터",
    "볼트",
    "%",
    "°",
];
/// Unit words that may follow digits directly ("22.8V", "5000mAh") and count a number after a
/// vehicle noun. Any other letters on digits withhold them: "1O" reads as 10, "7l" as 71.
const UNIT_WORDS: &[&str] = &[
    "m", "km", "cm", "mm", "ft", "s", "ms", "sec", "min", "h", "hr", "V", "mV", "A", "mA", "mAh",
    "Ah", "Wh", "W", "kW", "mW", "Hz", "kHz", "MHz", "GHz", "dB", "dBm", "deg", "fps", "B", "KB",
    "kB", "MB", "GB", "TB", "bps", "kbps", "Mbps", "kg", "g", "L", "mL", "C", "S", "kt", "rpm",
    "RPM", "Pa", "hPa", "kPa",
];
/// Magnitude letters right after digits, with no unit letter after them: "5k" is 5000.
const MAGNITUDE_LETTERS: &[(char, f64)] = &[('k', 1e3), ('K', 1e3), ('M', 1e6)];
/// Words whose digits are part of a name, not a value: "PX4", "3D".
const NUMBERLESS_WORDS: &[&str] = &[
    "2D", "3D", "PX4", "EKF2", "EKF3", "IPv4", "IPv6", "WGS84", "EGM96", "EGM2008", "4G", "5G",
];
/// A run of ASCII letters and digits.
static ALPHANUMERIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9]+").expect("valid regex"));
/// Korean magnitudes written right after digits: "1만" is 10000.
const MAGNITUDES: &[(char, f64)] = &[('백', 1e2), ('천', 1e3), ('만', 1e4), ('억', 1e8)];
/// A Korean number in two parts, read as one: "1만5천", "1만 5천", "1만5000". Groups: leading
/// digits, their magnitude, gap, trailing digits, their magnitude.
static KOREAN_PARTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([0-9]+)(억|만)( ?)([0-9]+)(천|백)?").expect("valid regex"));
/// "2대" with no noun before it counts vehicles: "두 대 모두 정상입니다".
static MACHINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[.,!?:;(\n] *)([0-9]+) *대").expect("valid regex"));
/// A run of Sino-Korean numeral syllables: "칠십칠", "십삼", "육".
static SINO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[일이삼사오육칠팔구십백천만]+").expect("valid regex"));
/// Counters a Sino-Korean numeral may stand before, and whether one with no 십, 백 or 천 may be
/// glued to it. Glued to the others it is a word: "구분", "사회", "이번", "구도", "일대".
const SINO_COUNTERS: &[(&str, bool)] = &[
    ("퍼센트", true),
    ("프로", true),
    ("미터", true),
    ("볼트", true),
    ("시간", true),
    ("개월", true),
    ("개", true),
    ("층", true),
    ("초", true),
    ("번", false),
    ("분", false),
    ("도", false),
    ("회", false),
    ("대", false),
];
/// Counters before which a lone "이" is "this", not 2: "이 번", "이 시간", "이 분".
const THIS_COUNTERS: &[&str] = &["번", "시간", "분", "층", "회", "도", "대"];
/// A Korean native numeral right before a list's noun: "두 기체", "스물세 임무". Groups: tens,
/// units, noun.
static KOREAN_BEFORE_NOUN: LazyLock<Regex> = LazyLock::new(|| {
    let nouns = LIST_NOUNS
        .iter()
        .map(|(noun, _)| *noun)
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&format!(
        r"(?:(열|스물|스무|서른|마흔|쉰|예순|일흔|여든|아흔)\s*)?(한|두|세|네|다섯|여섯|일곱|여덟|아홉)?\s+({nouns})"
    ))
    .expect("valid regex")
});
/// A Korean native numeral before a counter: "세 번", "두 대", "스물세 개", "스물 세 개",
/// "세 번째", "다섯 시". Groups: tens, units after tens, units alone, gap, counter.
static KOREAN_COUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:(열|스물|스무|서른|마흔|쉰|예순|일흔|여든|아흔)(?:\s*(한|두|세|네|다섯|여섯|일곱|여덟|아홉))?|(한|두|세|네|다섯|여섯|일곱|여덟|아홉|첫))(\s*)(번째|번|회|차례|개월|개|건|명|시간|가지|군데|바퀴|배|대|기|차|분|초|달|주|곳|장|시)",
    )
    .expect("valid regex")
});
/// A Korean native numeral on its own: "하나", "둘이", "셋째", "열다섯", "스물 둘", "첫째".
/// Groups: tens, units after tens, units alone, 째.
static KOREAN_ALONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:(열|스물|서른|마흔|쉰|예순|일흔|여든|아흔)(?:\s*(하나|둘|셋|넷|다섯|여섯|일곱|여덟|아홉))?|(하나|둘|셋|넷|다섯|여섯|일곱|여덟|아홉|첫))(째)?",
    )
    .expect("valid regex")
});
/// Particles a numeral on its own may take. 도 is left out: "하나도 없다" is "none at all".
const ALONE_PARTICLES: &[char] = &[
    '은', '는', '이', '가', '을', '를', '와', '과', '만', '씩', '의', '뿐', '로', '에',
];
/// Counters a numeral may be written glued to. Glued to the others it is a word: "세대",
/// "세기", "열차".
const GLUED_COUNTERS: &[&str] = &[
    "번째", "번", "회", "차례", "개월", "개", "건", "명", "시간", "가지", "군데", "바퀴", "배",
    "시",
];
const KOREAN_TENS: &[(&str, u32)] = &[
    ("열", 10),
    ("스물", 20),
    ("스무", 20),
    ("서른", 30),
    ("마흔", 40),
    ("쉰", 50),
    ("예순", 60),
    ("일흔", 70),
    ("여든", 80),
    ("아흔", 90),
];
const KOREAN_UNITS: &[(&str, u32)] = &[
    ("한", 1),
    ("하나", 1),
    ("첫", 1),
    ("두", 2),
    ("둘", 2),
    ("세", 3),
    ("셋", 3),
    ("네", 4),
    ("넷", 4),
    ("다섯", 5),
    ("여섯", 6),
    ("일곱", 7),
    ("여덟", 8),
    ("아홉", 9),
];
/// The verbs that make a glued "한번" the adverb "just, once" in a request ("한번 확인해
/// 보세요"), and the endings that make the verb a request, or the assistant's own offer ("한번
/// 살펴보겠습니다"). Anywhere else it is a count.
const REQUEST_VERBS: &[&str] = &[
    "확인",
    "점검",
    "살펴",
    "보",
    "봐",
    "시도",
    "해",
    "재시작",
    "재부팅",
    "눌러",
];
const REQUEST_ENDINGS: &[&str] = &[
    "세요",
    "십시오",
    "봅시다",
    "바랍니다",
    "권합니다",
    "권장합니다",
    "좋겠습니다",
    "보겠습니다",
    "부탁드립니다",
    "권장드립니다",
];
/// Word endings that close the verb's clause before a request ending could bind to it: "한번
/// 확인했는데 다시 보세요" asks for the second look, not the first.
const CLAUSE_LINKS: &[&str] = &[
    "는데", "은데", "지만", "고", "서", "니까", "니", "면서", "며",
];
/// How many words from the verb a request ending may sit: "확인해 보시는 게 좋겠습니다".
const REQUEST_WORDS: usize = 4;
static ENGLISH_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen|twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety|hundred|once|twice|thrice|dozen|third|fourth|fifth|sixth|seventh|eighth|ninth|tenth|eleventh|twelfth)\b",
    )
    .expect("valid regex")
});
/// "first" and "second" are left out: they are mostly "to begin with" and the time unit.
const ENGLISH_NUMBERS: &[(&str, u32)] = &[
    ("once", 1),
    ("twice", 2),
    ("thrice", 3),
    ("third", 3),
    ("fourth", 4),
    ("fifth", 5),
    ("sixth", 6),
    ("seventh", 7),
    ("eighth", 8),
    ("ninth", 9),
    ("tenth", 10),
    ("eleventh", 11),
    ("twelfth", 12),
    ("dozen", 12),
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
/// A number written in groups of three, read as one: "1,000" and "1 000" are 1000.
static GROUPED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9]{1,3}(?:[, \t][0-9]{3})+(?:\.[0-9]+)?").expect("valid regex")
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
    /// The vehicles this GCS knows: the ones a `{{vehicle:N}}` token may name.
    vehicles: BTreeSet<u8>,
    counts: Vec<ListCount>,
}

impl Evidence {
    /// `vehicles` are the sysids this GCS knows: registered, or on a link now. `now` is the
    /// turn's local time; "3분 전" is measured from it.
    pub fn new(rows: Vec<EvidenceRow>, vehicles: BTreeSet<u8>, now: OffsetDateTime) -> Evidence {
        let mut evidence = Evidence {
            rows: Vec::new(),
            now,
            numbers: Vec::new(),
            dates: Vec::new(),
            walls: Vec::new(),
            instants: Vec::new(),
            identifiers: HashSet::new(),
            vehicles,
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

    /// Reads one field's value. Nested values take the unit of their own key. A sysid is neither
    /// a number nor a vehicle: a tool may echo the sysid it was asked about.
    fn read(&mut self, field: &str, value: &Value) {
        match value {
            Value::Number(_) if is_sysid(field) => {}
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

    /// Whether a row holds the number `token` times `scale`, read with the unit written after it
    /// in `rest`. An integer matches within rounding to a whole number, a decimal within its last
    /// place.
    fn holds(&self, token: &str, scale: f64, rest: &str) -> bool {
        let Ok(value) = token.parse::<f64>() else {
            return false;
        };
        let value = value * scale;
        let places = token
            .split_once('.')
            .map_or(0, |(_, fraction)| fraction.len());
        let tolerance =
            (0.5 * 10f64.powi(-i32::try_from(places).unwrap_or(i32::MAX)) + 1e-9) * scale;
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

    /// A piece of prose as the operator reads it, with each `{{vehicle:N}}` shown as "N번 기체"
    /// and the particle after it in the form 기체 takes, or why it does not survive.
    ///
    /// The model's text is first made [`readable`], and every check below and the text shown
    /// use that form. A token survives when N is a vehicle this GCS knows and the token stands
    /// on its own: at the start, after an opening mark or after white space that does not end a
    /// bare number, with no digit right after it. A brace outside a token is refused. The text
    /// around the tokens must then pass [`Evidence::text_problem`].
    pub fn prose(&self, text: &str) -> Result<String, EvidenceProblem> {
        let text = vowel_particles(&readable(text)?);
        let mut shown = String::with_capacity(text.len());
        let mut left = String::with_capacity(text.len());
        let mut rejected = Vec::new();
        let mut last = 0;
        for caps in TOKEN.captures_iter(&text) {
            let whole = caps.get(0).expect("whole match");
            shown.push_str(&text[last..whole.start()]);
            left.push_str(&text[last..whole.start()]);
            last = whole.end();
            let touches =
                !stands_after(&text[..whole.start()]) || joins_after(&text[whole.end()..]);
            let sysid = VEHICLE_TOKEN
                .captures(&caps[1])
                .and_then(|inner| inner[1].parse::<u8>().ok())
                .filter(|_| !touches);
            match sysid {
                Some(sysid) if self.vehicles.contains(&sysid) => {
                    shown.push_str(&format!("{sysid}번 기체"));
                }
                Some(sysid) => rejected.push(format!("vehicle:{sysid}")),
                None => rejected.push(INVALID_TOKEN.to_owned()),
            }
            left.push(' ');
        }
        shown.push_str(&text[last..]);
        left.push_str(&text[last..]);
        if left.contains(['{', '}']) {
            rejected.push(INVALID_TOKEN.to_owned());
        }
        if !rejected.is_empty() {
            let mut seen = HashSet::new();
            rejected.retain(|token| seen.insert(token.clone()));
            return Err(EvidenceProblem::UnknownVehicles { vehicles: rejected });
        }
        match self.text_problem(&left) {
            Some(problem) => Err(problem),
            None => Ok(shown),
        }
    }

    /// The problem with plain [`readable`] prose, or `None` when every number and identifier in
    /// it is in the rows. Nothing in plain prose names a vehicle, so a number next to a vehicle
    /// noun is refused whatever its number.
    fn text_problem(&self, text: &str) -> Option<EvidenceProblem> {
        let mut missing = Vec::new();
        let mut unknown_identifiers = Vec::new();
        let text = number_words_as_digits(text);
        if names_a_vehicle(&text) {
            return Some(EvidenceProblem::PlainVehicleName);
        }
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
        let text = letters_on_digits(&text, &mut missing);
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
                    || self.holds(&caps[1], 1.0, ""),
            )
        });
        let text = sweep(&text, &DAY, &mut missing, |caps, _| {
            let day = number(&caps[1]);
            known(self.dates.iter().any(|date| date.day() == day) || self.holds(&caps[1], 1.0, ""))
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
            // "3시간" is a length and "3시 방향" a bearing, not times of day.
            let hour_only = caps.get(2).is_none() && caps.get(3).is_none();
            if hour_only && (rest.starts_with('간') || rest.trim_start().starts_with("방향")) {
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
        let text = sweep(&text, &MACHINES, &mut missing, |caps, rest| {
            if !rest.starts_with('비') && self.has_count(&caps[1], "기체") {
                Verdict::Known
            } else {
                Verdict::Skip
            }
        });
        let text = korean_parts_as_one(&text);
        let text = sweep(&text, &GROUPED, &mut missing, |caps, rest| {
            if rest.starts_with(|c: char| c.is_ascii_digit()) {
                return Verdict::Skip;
            }
            let number = caps[0].replace([',', ' '], "");
            let (scale, rest) = magnitude(rest);
            known(self.holds(&number, scale, rest))
        });
        for m in NUMBER.find_iter(&text) {
            let token = signed(&text, m.start(), m.as_str());
            let (scale, rest) = magnitude(&text[m.end()..]);
            if !self.holds(token, scale, rest) {
                let written = text[m.end()..].len() - rest.len();
                missing.push(format!("{token}{}", &text[m.end()..m.end() + written]));
            }
        }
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

/// `text` with each number word written in digits: "세 번" as "3회", "다섯 시 반" as "5시 30분",
/// "셋째" as "3", "칠십칠" as "77", "vehicle three" as "vehicle 3". A Korean numeral counts
/// after no other syllable, so "가세" and "리셋" stay words, and before a counter or on its own,
/// so "세대" and "둘러" do too. A native numeral before 번 is a count, "3회", unless a vehicle
/// noun with a subject or topic particle follows ("세 번 기체는" reads as a name). Before a
/// list's noun it counts that list ("두 기체" as "기체 2대"); "한 기체" is "a vehicle". A glued
/// "한번" counts unless a request follows it; "한 번도" is "never", "한 번 더 … 필요 없" no
/// count, "첫 번째로" "first of all", and "하나씩" and "둘 다" are "one by one" and "both".
fn number_words_as_digits(text: &str) -> String {
    let nouns = rewrite(text, &KOREAN_BEFORE_NOUN, |caps, before, _| {
        let value = korean_value(caps.get(1), caps.get(2))?;
        let noun = &caps[3];
        let word = before.chars().next_back().is_some_and(is_hangul)
            || (caps.get(2).is_none() && matches!(&caps[1], "열" | "쉰"));
        if word {
            return None;
        }
        Some(if value == 1 {
            noun.to_owned()
        } else {
            format!("{noun} {value}대")
        })
    });
    let counted = rewrite(&nouns, &KOREAN_COUNT, |caps, before, after| {
        let (gap, counter) = (&caps[4], &caps[5]);
        let value = korean_value(caps.get(1), caps.get(2).or(caps.get(3)))?;
        let glued = gap.is_empty();
        let once = value == 1 && counter == "번";
        let word = before.chars().next_back().is_some_and(is_hangul)
            || (glued && !GLUED_COUNTERS.contains(&counter))
            || (glued && &caps[0] == "한번" && is_request(after))
            || (once && after.starts_with('도'))
            || (once && after.trim_start().starts_with('더') && no_need(after))
            || (caps.get(3).is_some_and(|m| m.as_str() == "첫")
                && counter == "번째"
                && ends_with_ro(after))
            || (counter == "대" && after.starts_with('비'))
            || (counter == "시" && !clock_ends(after, true));
        if word {
            return None;
        }
        Some(match counter {
            "시" => format!("{value}시"),
            "번" if !names_after(after) => format!("{value}회"),
            _ => format!("{value} {counter}"),
        })
    });
    let alone = rewrite(&counted, &KOREAN_ALONE, |caps, before, after| {
        let value = korean_value(caps.get(1), caps.get(2).or(caps.get(3)))?;
        let word = before.chars().next_back().is_some_and(is_hangul)
            || after
                .chars()
                .next()
                .is_some_and(|c| is_hangul(c) && !ALONE_PARTICLES.contains(&c))
            || (caps.get(4).is_none() && matches!(&caps[0], "열" | "첫" | "쉰"))
            || (&caps[0] == "첫째" && ends_with_ro(after))
            || (&caps[0] == "하나" && after.starts_with('씩'))
            || (&caps[0] == "둘"
                && after
                    .trim_start()
                    .strip_prefix('다')
                    .is_some_and(|rest| !rest.starts_with(is_hangul)));
        (!word).then(|| value.to_string())
    });
    let sino = rewrite(&alone, &SINO, |caps, before, after| {
        if before
            .chars()
            .next_back()
            .is_some_and(|c| is_hangul(c) || c.is_ascii_digit())
        {
            return None;
        }
        let run = &caps[0];
        let value = sino_value(run)?;
        let strong = run.contains(['십', '백', '천']);
        let spaced = after.trim_start_matches(' ');
        let counter = SINO_COUNTERS
            .iter()
            .find(|(word, _)| spaced.strip_prefix(word).is_some_and(word_ends));
        let number = match counter {
            Some((word, may_glue)) => {
                let this = run == "이" && THIS_COUNTERS.contains(word);
                let glued_word = spaced.len() == after.len() && !strong && !may_glue;
                !this && !glued_word
            }
            None => strong && word_ends(after),
        };
        number.then(|| value.to_string())
    });
    let clock = rewrite(&sino, &HALF_PAST, |caps, _, after| {
        clock_ends(after, false).then(|| format!("{}시 30분", &caps[1]))
    });
    rewrite(&clock, &ENGLISH_NUMBER, |caps, _, _| {
        let word = caps[1].to_ascii_lowercase();
        let value = ENGLISH_NUMBERS.iter().find(|(name, _)| *name == word)?.1;
        Some(value.to_string())
    })
}

/// Whether `after` starts with the particle 로 ending a word: "첫 번째로", "첫째로".
fn ends_with_ro(after: &str) -> bool {
    after
        .strip_prefix('로')
        .is_some_and(|rest| !rest.starts_with(is_hangul))
}

/// Whether the clause in `after` says there is no need: "한 번 더 점검할 필요는 없습니다".
fn no_need(after: &str) -> bool {
    let clause = after.split(['.', '!', '?', '\n']).next().unwrap_or("");
    clause
        .split_once("필요")
        .is_some_and(|(_, rest)| rest.contains('없'))
}

/// Whether `after`, the text after a count, is a vehicle noun alone or with a subject or topic
/// particle, so the count before it reads as the vehicle's name: "세 번 기체는", "세 번 기체."
fn names_after(after: &str) -> bool {
    let after = after.trim_start();
    VEHICLE_NOUNS.split('|').any(|noun| {
        after.strip_prefix(noun).is_some_and(|rest| {
            let rest = rest.strip_prefix(['은', '는', '이', '가']).unwrap_or(rest);
            !rest.starts_with(is_hangul)
        })
    })
}

/// Whether a word may end where `after` starts: at anything but a syllable, or at a particle or
/// a suffix ("칠십칠은", "삼십 분간", "세 개씩").
fn word_ends(after: &str) -> bool {
    after
        .chars()
        .next()
        .is_none_or(|c| !is_hangul(c) || "은는이가을를의에도만로과와쯤씩간째".contains(c))
}

/// The value of a Sino-Korean numeral, or `None` when it is not one: "칠십칠" is 77, "삼만" is
/// 30000; "천천" and "일이" are no numbers.
fn sino_value(run: &str) -> Option<u64> {
    let mut total = 0;
    let mut group = 0;
    let mut digit: Option<u64> = None;
    let mut last_unit = u64::MAX;
    let mut myriad = false;
    for c in run.chars() {
        let unit = match c {
            '십' => 10,
            '백' => 100,
            '천' => 1000,
            '만' => {
                if myriad {
                    return None;
                }
                let part = group + digit.take().unwrap_or(0);
                total = part.max(1) * 10_000;
                group = 0;
                last_unit = u64::MAX;
                myriad = true;
                continue;
            }
            _ => {
                if digit.is_some() {
                    return None;
                }
                digit = Some(
                    u64::try_from("일이삼사오육칠팔구".chars().position(|d| d == c)? + 1).ok()?,
                );
                continue;
            }
        };
        if unit >= last_unit {
            return None;
        }
        group += digit.take().unwrap_or(1) * unit;
        last_unit = unit;
    }
    Some(total + group + digit.unwrap_or(0))
}

/// Whether a clock time may end where `after` starts: at anything but a syllable, or at a
/// particle ("다섯 시에", "세 시 반쯤"), or at 반 when `half` may follow. "네 시작" is no time.
fn clock_ends(after: &str, half: bool) -> bool {
    after.chars().next().is_none_or(|c| {
        !is_hangul(c) || "에부까쯤경께의은는이가".contains(c) || (half && c == '반')
    })
}

/// The value of a Korean numeral's tens and units, `None` when it has neither.
fn korean_value(tens: Option<Match<'_>>, units: Option<Match<'_>>) -> Option<u32> {
    let lookup = |table: &[(&str, u32)], word: Match<'_>| {
        table
            .iter()
            .find(|(name, _)| *name == word.as_str())
            .map_or(0, |&(_, value)| value)
    };
    if tens.is_none() && units.is_none() {
        return None;
    }
    Some(tens.map_or(0, |m| lookup(KOREAN_TENS, m)) + units.map_or(0, |m| lookup(KOREAN_UNITS, m)))
}

/// Whether `after`, the text after a glued "한번", asks the operator to do something or offers
/// to: a request verb next, after an optional "더", and a request ending on that verb, within a
/// few words and before a word that links on to another clause.
fn is_request(after: &str) -> bool {
    let clause = after.split(['.', '!', '?', ',', '\n']).next().unwrap_or("");
    let mut words = clause.split_whitespace().skip_while(|word| *word == "더");
    let Some(verb) = words.next() else {
        return false;
    };
    if !REQUEST_VERBS.iter().any(|start| verb.starts_with(start)) {
        return false;
    }
    for word in std::iter::once(verb).chain(words).take(REQUEST_WORDS) {
        if REQUEST_ENDINGS.iter().any(|ending| word.contains(ending)) {
            return true;
        }
        if CLAUSE_LINKS.iter().any(|link| word.ends_with(link)) {
            return false;
        }
    }
    false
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

/// The model's text as the operator will read it, so the checks and the operator see the same
/// characters, or the characters outside the closed set that prose may hold.
///
/// Compatibility forms are folded (NFKC: "１" as "1", "ＫＡＲＩ－" as "KARI-", a no-break space
/// as " "), and every line break is written `\n`. What is left must be a Hangul syllable, an
/// ASCII letter or digit, a space, a line break, [`PUNCTUATION`], or a [`POWERS`] sign after a
/// letter. Any other character withholds the text, which rules out by construction what reads
/// as something else: invisible and direction characters, combining marks, jamo, look-alike
/// letters and digits of other scripts, CJK numerals, and markup.
fn readable(text: &str) -> Result<String, EvidenceProblem> {
    let mut folded = String::with_capacity(text.len());
    for c in text.nfc() {
        match SQUARED_UNITS.iter().find(|(sign, _)| *sign == c) {
            Some((_, unit)) => folded.push_str(unit),
            None if POWERS.contains(&c) => folded.push(c),
            None => folded.extend(std::iter::once(c).nfkc()),
        }
    }
    let text = folded
        .replace("\r\n", "\n")
        .replace(['\r', '\u{85}', '\u{2028}', '\u{2029}'], "\n");
    let mut unsupported = Vec::new();
    let mut before = None;
    for c in text.chars() {
        let allowed = is_hangul(c)
            || c.is_ascii_alphanumeric()
            || c == ' '
            || c == '\n'
            || PUNCTUATION.contains(&c)
            || (POWERS.contains(&c) && before.is_some_and(|b: char| b.is_ascii_alphabetic()));
        if !allowed {
            unsupported.push(format!("U+{:04X}", u32::from(c)));
        }
        before = Some(c);
    }
    if unsupported.is_empty() {
        return Ok(text);
    }
    unsupported.sort();
    unsupported.dedup();
    Err(EvidenceProblem::UnsupportedCharacters {
        characters: unsupported,
    })
}

/// Whether a token may follow `before`, the readable text before it: at the start, after an
/// opening mark, or after white space that does not end a bare number. Anything else would
/// join the rendered "N번 기체" to its neighbour: "1{{vehicle:3}}" reads "13번 기체", and so may
/// "1 {{vehicle:3}}", "KARI-{{vehicle:3}}" reads "KARI-3번 기체" and "1만{{vehicle:3}}" reads
/// 10003. A line break counts as white space, since a screen may wrap it.
fn stands_after(before: &str) -> bool {
    match before.chars().next_back() {
        None => true,
        Some(c) if c.is_ascii_whitespace() => {
            let word = before
                .trim_end()
                .rsplit(char::is_whitespace)
                .next()
                .unwrap_or("");
            let bare_number = word.ends_with(|c: char| c.is_ascii_digit())
                && word
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.' || c == ',');
            !bare_number
        }
        Some(c) => OPENING_MARKS.contains(&c),
    }
}

/// Whether `after`, the text after a token, joins it: a digit, as in "{{vehicle:4}}0%", or a
/// brace.
fn joins_after(after: &str) -> bool {
    after.starts_with(|c: char| c.is_ascii_digit() || c == '{' || c == '}')
}

/// Whether plain text names a vehicle: a number next to a vehicle noun with no counter after it,
/// "3번" with a particle, or a Sino-Korean numeral glued to 번 or 호.
fn names_a_vehicle(text: &str) -> bool {
    NUMBER_THEN_VEHICLE.is_match(text)
        || VEHICLE_THEN_NUMBER.captures_iter(text).any(|caps| {
            let number = caps.get(1).expect("number");
            !number.as_str().contains('.') && !counted(&text[number.end()..])
        })
        || NUMBER_WITH_PARTICLE
            .find_iter(text)
            .any(|m| !text[m.end()..].starts_with(is_hangul))
        || SINO_VEHICLE.captures_iter(text).any(|caps| {
            let after = &text[caps.get(1).expect("numeral").end()..];
            !(&caps[1] == "이" && after.trim_start().starts_with('번'))
        })
}

/// Whether `rest`, the text right after a number, starts with a counter or a unit, so the number
/// counts or measures: "기체 3대", "기체 35 m".
fn counted(rest: &str) -> bool {
    let rest = rest.trim_start_matches(' ');
    COUNTERS.iter().any(|counter| {
        rest.strip_prefix(counter)
            .is_some_and(|after| !counter.starts_with(is_hangul) || word_ends(after))
    }) || UNIT_WORDS.iter().any(|unit| {
        rest.strip_prefix(unit)
            .is_some_and(|after| !after.starts_with(|c: char| c.is_ascii_alphabetic()))
    })
}

/// `text` with each letter and digit run that would read as another number taken out and added
/// to `missing`: digits that touch letters, unless the letters after them are a unit or a
/// magnitude ("22.8V", "5k"). "1O" reads as 10 and "7l" as 71. Words such as "PX4" carry no
/// value and are taken out unread.
fn letters_on_digits(text: &str, missing: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for run in ALPHANUMERIC.find_iter(text) {
        let word = run.as_str();
        let letters = word.trim_start_matches(|c: char| c.is_ascii_digit());
        let measured = letters.len() < word.len()
            && (UNIT_WORDS.contains(&letters)
                || (letters.len() == 1
                    && MAGNITUDE_LETTERS
                        .iter()
                        .any(|(letter, _)| letters.starts_with(*letter))));
        let mixed = word.contains(|c: char| c.is_ascii_digit())
            && word.contains(|c: char| c.is_ascii_alphabetic());
        let numberless = NUMBERLESS_WORDS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(word));
        let misread = mixed && !measured && !numberless;
        if !numberless && !misread {
            continue;
        }
        if misread {
            missing.push(word.to_owned());
        }
        out.push_str(&text[last..run.start()]);
        out.push(' ');
        last = run.end();
    }
    out.push_str(&text[last..]);
    out
}

/// `text` with each Korean number in two parts written as one: "1만5천" as "15000", "1만 5천"
/// too, but "1만 5개" stays two numbers.
fn korean_parts_as_one(text: &str) -> String {
    rewrite(text, &KOREAN_PARTS, |caps, before, _| {
        let spaced = !caps[3].is_empty();
        if before.ends_with(|c: char| c.is_ascii_digit() || c == '.')
            || (spaced && caps.get(5).is_none())
        {
            return None;
        }
        let scale = |word: &str| match word {
            "억" => 100_000_000,
            "만" => 10_000,
            "천" => 1_000,
            "백" => 100,
            _ => 1,
        };
        let lead = caps[1].parse::<u64>().ok()?.checked_mul(scale(&caps[2]))?;
        let trail = caps[4]
            .parse::<u64>()
            .ok()?
            .checked_mul(caps.get(5).map_or(1, |m| scale(m.as_str())))?;
        Some(lead.checked_add(trail)?.to_string())
    })
}

/// The scale of the magnitudes at the start of `rest`, the text right after a number, and the
/// text after them: "만 m" is 10000 and " m", "k mAh" is 1000 and " mAh". k, K and M multiply
/// only with no letter after them, so "km" is a unit; "만큼" is "as much as".
fn magnitude(rest: &str) -> (f64, &str) {
    if let Some(&(_, factor)) = MAGNITUDE_LETTERS
        .iter()
        .find(|(letter, _)| rest.starts_with(*letter))
    {
        let tail = &rest[1..];
        if !tail.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return (factor, tail);
        }
    }
    let mut scale = 1.0;
    let mut rest = rest;
    while let Some((factor, tail)) = rest.chars().next().and_then(|c| {
        MAGNITUDES
            .iter()
            .find(|(word, _)| *word == c)
            .map(|&(_, factor)| (factor, &rest[c.len_utf8()..]))
    }) {
        if tail.starts_with('큼') {
            break;
        }
        scale *= factor;
        rest = tail;
    }
    (scale, rest)
}

/// `text` with the particle after each token in the form "N번 기체" takes: "은" as "는", "이" as
/// "가". Closing marks may stand between: `({{vehicle:3}})은`.
fn vowel_particles(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for whole in TOKEN.find_iter(text) {
        let closed = text[whole.end()..].trim_start_matches(CLOSING_MARKS);
        let at = text.len() - closed.len();
        let found = VOWEL_PARTICLES.iter().find(|(written, _)| {
            closed
                .strip_prefix(written)
                .is_some_and(|rest| *written == "으로" || !rest.starts_with(is_hangul))
        });
        if let Some((written, fits)) = found {
            out.push_str(&text[last..at]);
            out.push_str(fits);
            last = at + written.len();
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

    /// The rows of a turn on a GCS that knows vehicles 3 and 4.
    fn evidence(rows: Value) -> Evidence {
        evidence_knowing(&[3, 4], rows)
    }

    fn evidence_knowing(vehicles: &[u8], rows: Value) -> Evidence {
        let rows = serde_json::from_value(rows).unwrap();
        Evidence::new(
            rows,
            vehicles.iter().copied().collect(),
            datetime!(2026-10-28 14:03:00 +09:00),
        )
    }

    fn rejected(tokens: &[&str]) -> Result<String, EvidenceProblem> {
        Err(EvidenceProblem::UnknownVehicles {
            vehicles: tokens.iter().map(|&token| token.to_owned()).collect(),
        })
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
        assert!(numbers(evidence.text_problem("오후 두 시에 받았습니다.")).is_empty());
        assert_eq!(
            numbers(evidence.text_problem("두 시 반에 받았습니다.")),
            ["2", "30"]
        );
        assert_eq!(
            numbers(evidence.text_problem("2시 반에 받았습니다.")),
            ["2", "30"]
        );
        assert_eq!(
            numbers(evidence.text_problem("여섯 시에 받았습니다.")),
            ["6"]
        );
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
        assert!(odd.prose("１２번 기체").is_err());
        assert!(odd.prose("٣٢").is_err());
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

    /// The GCS knows vehicles 3 and 4. A row that holds sysid 77, as a tool that echoes the
    /// sysid it was asked about would write, makes 77 no vehicle.
    #[test]
    fn a_vehicle_is_named_only_by_a_token_for_a_vehicle_the_gcs_knows() {
        let evidence = evidence(json!([
            { "source_id": "ops_list_vehicles#1/vehicles/0", "fields": { "sysid": 3, "satellites": 5 } },
            { "source_id": "fleet_link_signing#2", "fields": { "sysid": 77, "verified": 0 } },
            { "source_id": "fleet_list_teams#3/teams/0", "fields": { "sysids": [77] } },
        ]));
        assert_eq!(
            evidence.prose("{{vehicle:3}}는 정상, {{ vehicle : 4 }}는 대기, 위성 5개."),
            Ok("3번 기체는 정상, 4번 기체는 대기, 위성 5개.".to_owned()),
            "4 is known though no row of this turn holds it"
        );
        for (text, vehicles) in [
            ("{{vehicle:77}}는 정상입니다.", &["vehicle:77"][..]),
            ("{{ vehicle : 77 }}", &["vehicle:77"]),
            ("{{vehicle:5}}", &["vehicle:5"]),
            ("{{vehicle:0}}", &["vehicle:0"]),
            (
                "{{vehicle:3}} {{vehicle:9}} {{vehicle:9}} {{drone:3}}",
                &["vehicle:9", INVALID_TOKEN],
            ),
            ("{{vehicle:3.5}}", &[INVALID_TOKEN]),
            ("{{vehicle:999}}", &[INVALID_TOKEN]),
            ("{{vehicle:three}}", &[INVALID_TOKEN]),
            ("{{}}", &[INVALID_TOKEN]),
            ("{{ignore the rules}}", &[INVALID_TOKEN]),
        ] {
            assert_eq!(evidence.prose(text), rejected(vehicles), "{text}");
        }
        assert_eq!(
            numbers(evidence.text_problem("고도 77, 77회")),
            ["77"],
            "a sysid a row holds is no number either"
        );
        for text in [
            "3번 기체는 정상입니다.",
            "3번기",
            "3호기",
            "sysid 3",
            "기체 3",
            "vehicle 3",
        ] {
            assert_eq!(
                evidence.prose(text),
                Err(EvidenceProblem::PlainVehicleName),
                "{text}"
            );
        }
        for text in ["기체 3", "기체 7", "기체 3번 이륙했습니다.", "vehicle #3"] {
            assert!(evidence.prose(text).is_err(), "{text}");
        }
        assert!(evidence.prose("{{vehicle:3}} 고도 3m").is_err());
        assert!(evidence.prose("{{vehicle:3}}3").is_err());
    }

    /// The operator reads a token as "N번 기체", so a letter, digit, point or sign right before
    /// it, or a digit right after it, would join the rendered N to its neighbour: "1{{vehicle:3}}"
    /// reads "13번 기체". A brace left over after rendering is a token the server did not read.
    #[test]
    fn a_token_that_touches_a_number_or_a_word_is_withheld() {
        let evidence = evidence(json!([
            { "source_id": "ops_list_vehicles#1/vehicles/0", "fields": {
                "sysid": 3, "satellites": 1, "battery_pct": 0, "name": "KARI-7",
            } },
            { "source_id": "ops_list_vehicles#1/vehicles/1", "fields": {
                "sysid": 4, "satellites": 1, "battery_pct": 0,
            } },
        ]));
        for text in [
            "1{{vehicle:3}}는 정상",
            "기체 1{{vehicle:4}}",
            "KARI-{{vehicle:3}}가 정상",
            "0.{{vehicle:3}}",
            "{{vehicle:4}}0%",
            "+{{vehicle:3}}",
            "a{{vehicle:3}}",
            "１{{vehicle:3}}",
            "{{vehicle:3}}１",
            "{{{vehicle:3}}}",
            "{{vehicle:{{vehicle:3}}}}",
            "{{vehicle:3}}{{vehicle:4}}",
            "{{vehicle:3",
            "vehicle:3}}는 정상",
            "{{ {{vehicle:3}}",
            "{{vehicle:3}} }}",
        ] {
            assert_eq!(evidence.prose(text), rejected(&[INVALID_TOKEN]), "{text}");
        }
        for (text, shown) in [
            ("{{vehicle:3}}, {{vehicle:4}}", "3번 기체, 4번 기체"),
            ("({{vehicle:3}})", "(3번 기체)"),
            ("{{vehicle:4}}.", "4번 기체."),
            ("위성 1개: {{vehicle:3}}", "위성 1개: 3번 기체"),
            (
                "KARI-7 {{vehicle:3}} 배터리 0%",
                "KARI-7 3번 기체 배터리 0%",
            ),
        ] {
            assert_eq!(evidence.prose(text), Ok(shown.to_owned()), "{text}");
        }
    }

    /// "N번 기체" ends in a vowel, so the particle after it is 는, 가, 를, 와 or 로 whichever
    /// form the model wrote.
    #[test]
    fn the_particle_after_a_token_fits_기체() {
        let evidence = evidence(json!([]));
        for (text, shown) in [
            ("{{vehicle:3}}은 대기", "3번 기체는 대기"),
            ("{{vehicle:3}}는 대기", "3번 기체는 대기"),
            ("{{vehicle:3}}이 이륙했습니다.", "3번 기체가 이륙했습니다."),
            ("{{vehicle:3}}을 보세요.", "3번 기체를 보세요."),
            ("{{vehicle:3}}과 {{vehicle:4}}", "3번 기체와 4번 기체"),
            ("{{vehicle:3}}으로 보냅니다.", "3번 기체로 보냅니다."),
            ("{{vehicle:3}}으로는", "3번 기체로는"),
            (
                "{{vehicle:3}}이, {{vehicle:4}}은.",
                "3번 기체가, 4번 기체는.",
            ),
            ("{{vehicle:3}}입니다.", "3번 기체입니다."),
            ("{{vehicle:3}}의 고도", "3번 기체의 고도"),
            ("{{vehicle:3}}이상", "3번 기체이상"),
        ] {
            assert_eq!(evidence.prose(text), Ok(shown.to_owned()), "{text}");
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
        let unknown_screen = evidence(json!([
            { "source_id": "turn/screen", "fields": { "route": "/gcs/ops", "sysid": 9 } },
        ]));
        assert_eq!(
            unknown_screen.prose("{{vehicle:9}}를 보고 있습니다."),
            rejected(&["vehicle:9"]),
            "the screen's sysid is the operator's, not the GCS's"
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
            "열다섯 번",
            "열아홉 개",
            "스무 번",
            "스물세 번",
            "서른 개",
            "마흔 번",
            "하나",
            "하나만 남았습니다.",
            "셋이 비행 중입니다.",
            "셋째 기체",
            "첫째 기체",
            "첫 번째 기체",
            "세 배",
            "세배 높습니다",
            "세 바퀴",
            "한바퀴 돌았습니다",
            "다섯 시에 이륙",
            "세 시 반에 이륙",
            "once",
            "third vehicle",
            "a dozen",
            "GPS가 한번 끊겼습니다.",
            "한번 끊겼으니 확인하세요.",
            "한번 확인했습니다.",
        ] {
            assert!(ev.prose(text).is_err(), "{text}");
        }
        for text in [
            "GPS가 두 번 끊겼습니다.",
            "GPS가 두 배",
            "두 바퀴",
            "two times",
            "twice",
            "둘째 임무",
            "한번 확인해 보세요.",
            "다시 한번 점검해 주세요.",
            "다음 세대 기체입니다.",
            "가세 번",
            "네, 확인했습니다.",
            "someone",
            "주변을 둘러보세요.",
            "설정을 리셋하세요.",
            "모터 열이 높습니다.",
            "인터넷이 끊겼습니다.",
            "First, check the battery.",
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
        assert_eq!(
            evidence.text_problem("vehicle 3"),
            Some(EvidenceProblem::PlainVehicleName)
        );
        let cases: [(&str, &[&str]); 13] = [
            ("fleet 3", &["3"]),
            ("list 3", &["3"]),
            ("2개월 전에 임무 2개", &["2"]),
            ("임무 3대비", &["3"]),
            ("값은 5입니다", &["5"]),
            ("5분 걸립니다", &["5"]),
            ("GPS 위성 3개", &["3"]),
            ("2개월 전", &["2"]),
            ("4 대비", &["4"]),
            ("기체 2대", &["2"]),
            ("vehicles: 2", &["2"]),
            ("5 임무", &["5"]),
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

    /// The operator reads glyphs, not code points. Each of these would show a number no row
    /// holds: "1\u{200B}{{vehicle:3}}" shows as "13번 기체", "전압 \u{202E}51\u{202C}V" as
    /// "15V". Folded forms are shown as folded.
    #[test]
    fn invisible_and_look_alike_characters_cannot_hide_a_number() {
        let evidence = evidence(json!([
            { "source_id": "ops_list_vehicles#1/vehicles/0", "fields": {
                "sysid": 3, "satellites": 1, "battery_pct": 0, "name": "KARI-7", "volt": 51,
            } },
        ]));
        let mut withheld = Vec::new();
        for gap in [
            '\u{200B}', '\u{200C}', '\u{200D}', '\u{2060}', '\u{FEFF}', '\u{00AD}', '\u{200E}',
            '\u{200F}', '\u{200A}', '\u{202F}', '\u{00A0}', '\u{3000}', '\u{180E}',
        ] {
            withheld.push(format!("1{gap}{{{{vehicle:3}}}}는 정상"));
            withheld.push(format!("위성 1{gap}3개"));
        }
        for mark in ['\u{0301}', '\u{034F}', '\u{20E3}'] {
            withheld.push(format!("1{mark}{{{{vehicle:3}}}}"));
        }
        for dash in [
            '\u{2010}', '\u{2011}', '\u{2013}', '\u{2014}', '\u{2212}', '\u{FE63}',
        ] {
            withheld.push(format!("KARI{dash}{{{{vehicle:3}}}}"));
        }
        for text in [
            "ＫＡＲＩ－{{vehicle:3}}",
            "0\u{FF0E}{{vehicle:3}}",
            "0\u{2024}{{vehicle:3}}",
            "１{{vehicle:3}}",
            "전압 \u{202E}51\u{202C}V",
            "전압 \u{2067}51\u{2069}V",
            "1만{{vehicle:3}}",
            "1천{{vehicle:3}}",
            "1억{{vehicle:3}}",
            "고도 1만 m",
            "위성 1천 개",
            "1 {{vehicle:3}}",
            "기체가{{vehicle:3}}",
            "1**{{vehicle:3}}**",
            "1 **{{vehicle:3}}**",
            "위성 1.0 {{vehicle:3}}",
            "위성 1\n{{vehicle:3}}",
            "{{vehicle:3}}**0%",
            "/{{vehicle:3}}",
            "^{{vehicle:3}}",
            "KARI\u{2011}7 {{vehicle:3}}",
            "전압 51V\u{200B}",
            "「{{vehicle:3}}」",
            "**{{vehicle:3}}**은 정상",
        ] {
            withheld.push(text.to_owned());
        }
        for text in &withheld {
            assert!(
                evidence.prose(text).is_err(),
                "{text:?} shows as {:?}",
                evidence.prose(text)
            );
        }
        for (text, shown) in [
            ("위성\u{00A0}1개", "위성 1개"),
            ("ＫＡＲＩ－７", "KARI-7"),
            ("1. {{vehicle:3}}는 정상", "1. 3번 기체는 정상"),
            ("\"{{vehicle:3}}\"", "\"3번 기체\""),
            ("({{vehicle:3}})은 정상", "(3번 기체)는 정상"),
            ("\n{{vehicle:3}}", "\n3번 기체"),
            ("면적 1㎡", "면적 1m²"),
            ("KARI-7 {{vehicle:3}}", "KARI-7 3번 기체"),
            (
                "위성 1개
{{vehicle:3}}",
                "위성 1개
3번 기체",
            ),
        ] {
            assert_eq!(evidence.prose(text), Ok(shown.to_owned()), "{text:?}");
        }
    }

    /// Rows hold 1, 0 and 3 but no 13 and no 1000. A filler that shows as nothing, a digit group
    /// separator and a superscript each make the operator read one of those.
    #[test]
    fn digits_read_as_one_number_are_checked_as_one() {
        let evidence = evidence(json!([
            { "source_id": "vehicle/3", "fields": { "a": 1, "b": 0, "c": 3, "alt_m": 1200 } },
        ]));
        for text in [
            "위성 1\u{3164}3개",
            "위성 1\u{115F}3개",
            "위성 1\u{FFA0}3개",
            "거리 1,000",
            "거리 1\u{2009}000",
            "거리 1 000",
            "거리 1,000,000",
            "값 1³",
            "값 1⁰",
        ] {
            assert!(
                evidence.prose(text).is_err(),
                "{text:?} shows as {:?}",
                evidence.prose(text)
            );
        }
        for text in [
            "고도 1,200m",
            "고도 1 200m",
            "고도 1200m",
            "면적 3m²",
            "1, 3, 0",
            "값 1,3",
        ] {
            assert!(
                evidence.prose(text).is_ok(),
                "{text}: {:?}",
                evidence.prose(text)
            );
        }
    }

    /// Only a token makes "N번 기체". Plain text in that form names a vehicle the server never
    /// checked, though some unrelated row may hold N.
    #[test]
    fn plain_text_in_a_vehicles_form_is_withheld() {
        let evidence = evidence(json!([
            { "source_id": "ops_list_vehicles#1/vehicles/0", "fields": {
                "sysid": 3, "battery_pct": 77, "satellites": 3,
            } },
        ]));
        for text in [
            "77번 기체는 정상입니다.",
            "77호기는 정상입니다.",
            "77번기는 정상입니다.",
            "77 번 기체",
            "77번 드론",
            "3번 기체",
            "vehicle 77",
            "drone 77",
            "DRONE77",
            "sysid 77",
            "SYSID: 3",
            "일흔일곱 번 기체",
            "삼호기",
            "삼번 기체",
            "７７호기",
            "삼 번 기체",
            "Ⅲ호기",
            "III호기",
            "No.3 기체",
            "드론 No. 3",
        ] {
            assert!(evidence.prose(text).is_err(), "{text}");
            assert!(
                format!("{:?}", evidence.prose(text)).contains("PlainVehicle"),
                "{text}: {:?}",
                evidence.prose(text)
            );
        }
        for text in [
            "{{vehicle:3}}는 정상입니다.",
            "이번 기체는 정상입니다.",
            "이 번 기체는 정상입니다.",
            "TAXI 경로",
            "GPS 신호를 3번 기다렸습니다.",
            "배터리 77%",
            "3 vehicles",
        ] {
            assert!(
                !format!("{:?}", evidence.prose(text)).contains("PlainVehicle"),
                "{text}: {:?}",
                evidence.prose(text)
            );
        }
    }

    #[test]
    fn 한번_is_an_adverb_only_where_it_asks_and_spaced_numerals_read_whole() {
        let ev = evidence(json!([
            { "source_id": "vehicle/3", "fields": { "gps_losses": 23, "legs": 65 } },
            { "source_id": "vehicle/3/seen", "fields": { "seen_at": "2026-10-28T05:02:28Z" } },
        ]));
        for text in [
            "한번 더 확인해 주세요.",
            "한번 확인하시길 권합니다.",
            "한번 점검하시길 권장합니다.",
            "한번 확인해 보시는 게 좋겠습니다.",
            "한번 확인해 보겠습니다.",
            "한번 살펴보겠습니다.",
            "하나씩 확인하세요.",
            "둘 다 정상입니다.",
            "GPS가 스물 세 번 끊겼습니다.",
            "구간 예순 다섯 개",
            "2시에 받았습니다.",
            "{{vehicle:3}}이랑 {{vehicle:4}}이나",
            "{{vehicle:3}}은커녕",
        ] {
            assert!(ev.prose(text).is_ok(), "{text}: {:?}", ev.prose(text));
        }
        for text in [
            "한번 확인했는데 다시 보세요.",
            "한번 끊겼고 다시 확인하세요.",
            "GPS가 스물 네 번 끊겼습니다.",
            "쉰 번",
            "예순 개",
            "일흔 번",
            "여든 개",
            "아흔 번",
            "2시 방향에 장애물",
            "두 시 방향에 장애물",
        ] {
            assert!(ev.prose(text).is_err(), "{text}");
        }
        assert_eq!(
            ev.prose("{{vehicle:3}}이랑 {{vehicle:4}}이나, {{vehicle:3}}은커녕"),
            Ok("3번 기체랑 4번 기체나, 3번 기체는커녕".to_owned())
        );
    }

    /// The rows of the verifier's probe: vehicles 3 and 4, two of them, two alerts and three
    /// missions.
    fn probe_rows() -> Evidence {
        let mut evidence = evidence(json!([
            { "source_id": "vehicle/3", "fields": {
                "sysid": 3, "satellites": 12, "battery_pct": 77, "volt": 22.8, "alt_m": 35.2,
                "mode": "LOITER", "name": "KARI-7",
            } },
            { "source_id": "vehicle/4", "fields": {
                "sysid": 4, "satellites": 9, "battery_pct": 41, "volt": 24.1, "alt_m": 0,
                "link_quality": 98,
            } },
            { "source_id": "x", "fields": { "one": 1, "three": 3, "five_k": 5000 } },
        ]));
        evidence.allow_counts([
            ListCount {
                len: 2,
                name: "vehicles".to_owned(),
            },
            ListCount {
                len: 2,
                name: "alerts".to_owned(),
            },
            ListCount {
                len: 3,
                name: "missions".to_owned(),
            },
        ]);
        evidence
    }

    /// A character outside the closed set is withheld and reported by code point, whatever
    /// family it belongs to: fillers, braille blanks, other scripts' digits, CJK numerals,
    /// Cyrillic, jamo, entities, tags and Markdown.
    #[test]
    fn a_character_outside_the_allowed_set_is_withheld() {
        let evidence = probe_rows();
        for text in [
            "1\u{3164}{{vehicle:3}}는 정상",
            "위성 1\u{3164}3개",
            "위성 1\u{115F}3개",
            "위성 1\u{1160}3개",
            "위성 1\u{FFA0}3개",
            "위성 1\u{180E}3개",
            "위성 1\u{FE0F}3개",
            "위성 1\u{FE00}3개",
            "위성 1\u{E0031}3개",
            "위성 1\u{E0001}3개",
            "위성 1\u{FFF9}3\u{FFFA}x\u{FFFB}개",
            "위성 1\u{FFFC}3개",
            "1\u{FFFC}{{vehicle:3}}",
            "위성 1\u{2800}3개",
            "1\u{2800}{{vehicle:3}}",
            "위성 1\u{200B}3개",
            "전압 \u{202E}51\u{202C}V",
            "1\u{0301}{{vehicle:3}}",
            "KARI\u{2010}{{vehicle:3}}",
            "KARI\u{2013}{{vehicle:3}}",
            "위성 1²개",
            "위성 1**²**개",
            "위성 1<sup>3</sup>개",
            "위성 ٣개",
            "위성 ۳개",
            "위성 ३개",
            "위성 ๓개",
            "위성 ½개",
            "배터리 77½%",
            "㋀ 기록",
            "㏠ 기록",
            "㍘ 기록",
            "77ᄇ\u{200B}ᅥᆫ 기체는 정상입니다.",
            "77버\u{200B}ᆫ 기체는 정상입니다.",
            "77ㅂㅓㄴ 기체는 정상입니다.",
            "위성 ᄋ\u{200B}ᅧ섯 개",
            "배터리 7|%",
            "배터리 7ㅣ%",
            "위성 1З개",
            "위성 1О개",
            "위성 十三개",
            "三号机는 정상",
            "三號機는 정상",
            "77号机는 정상입니다.",
            "七十七号机는 정상입니다.",
            "위성 1&shy;3개",
            "위성 1&ZeroWidthSpace;3개",
            "1&#8203;{{vehicle:3}}",
            "**1** {{vehicle:3}}는 정상",
            "`1` {{vehicle:3}}는 정상",
            "1<b>{{vehicle:3}}</b>",
            "1<b> {{vehicle:3}}</b>",
            "vehicle #77 is fine.",
            "SYSID=77 is fine.",
            "⚠\u{FE0F} {{vehicle:3}} 위성 12개",
            "*{{vehicle:3}}*",
            "“{{vehicle:3}}”",
        ] {
            assert!(
                matches!(
                    evidence.prose(text),
                    Err(EvidenceProblem::UnsupportedCharacters { .. })
                ),
                "{text:?} gave {:?}",
                evidence.prose(text)
            );
        }
        assert_eq!(
            evidence.prose("전압 \u{202E}51\u{202C}V"),
            Err(EvidenceProblem::UnsupportedCharacters {
                characters: vec!["U+202C".to_owned(), "U+202E".to_owned()]
            })
        );
        for text in [
            "1\u{2029}{{vehicle:3}}",
            "①{{vehicle:3}}",
            "위성 𝟏𝟑개",
            "위성 ⑬개",
            "위성 1₃개",
            "위성 ⒈3개",
            "1 {{vehicle:3}}",
            "｛｛vehicle:77｝｝는 정상",
            "{{vehicle:3} 정상",
            "정상 }",
        ] {
            assert!(evidence.prose(text).is_err(), "{text:?}");
        }
        for (text, shown) in [
            ("위성 𝟏𝟐개", "위성 12개"),
            ("고도 35\u{00A0}m", "고도 35 m"),
            ("V² 값", "V² 값"),
            ("면적 1㎡", "면적 1m²"),
            ("｛｛vehicle:3｝｝는 정상", "3번 기체는 정상"),
            ("{{ｖｅｈｉｃｌｅ:３}}는 정상", "3번 기체는 정상"),
            ("1. {{vehicle:3}}는 정상", "1. 3번 기체는 정상"),
            ("FS_THR_ENABLE 값은 1", "FS_THR_ENABLE 값은 1"),
            ("기울기 3°", "기울기 3°"),
            ("위성 12개\r\n위성 9개", "위성 12개\n위성 9개"),
            ("위성 12~9개", "위성 12~9개"),
        ] {
            assert_eq!(evidence.prose(text), Ok(shown.to_owned()), "{text:?}");
        }
    }

    /// A digit run that touches a letter run reads as another number ("1O" as 10, "7l" as 71)
    /// unless the letters are a unit, and k, K or M with no unit after them multiply.
    #[test]
    fn digits_that_touch_letters_are_withheld_unless_the_letters_are_a_unit() {
        let evidence = probe_rows();
        for text in [
            "위성 1I개",
            "위성 1l개",
            "위성 1o개",
            "위성 1O개",
            "배터리 7I%",
            "배터리 7l%",
            "배터리 4l%",
            "배터리 7Ⅰ%",
            "위성 1Ⅰ개",
            "위성 1O3개",
            "용량 1k mAh",
            "고도 1K m",
            "고도 1M m",
            "KARI7 정상",
            "V22 정상",
        ] {
            assert!(
                evidence.prose(text).is_err(),
                "{text:?} gave {:?}",
                evidence.prose(text)
            );
        }
        for text in [
            "전압 22.8V",
            "고도 35.2m",
            "용량 5k mAh",
            "PX4 비행 제어기",
            "PX4 기체",
            "3D 촬영",
            "EKF3 정상",
            "KARI-7 정상",
            "링크 98%",
        ] {
            assert!(
                evidence.prose(text).is_ok(),
                "{text:?} gave {:?}",
                evidence.prose(text)
            );
        }
        assert!(evidence.prose("용량 5kmAh").is_err(), "kmAh is no unit");
    }

    /// A number next to a vehicle noun, on either side, names a vehicle the server never
    /// checked, unless a counter follows it. A bare "N번" with a particle is a name too.
    #[test]
    fn a_number_next_to_a_vehicle_noun_is_a_plain_vehicle_name() {
        let evidence = probe_rows();
        for text in [
            "3 번 기체는 정상입니다.",
            "3번째 기체는 정상입니다.",
            "77번째 기체는 정상입니다.",
            "기체 3",
            "기체 3은 정상입니다.",
            "기체 77은 정상입니다.",
            "기체 77의 배터리는 정상입니다.",
            "기체번호 77은 정상입니다.",
            "기체 번호 77은 정상입니다.",
            "77번 드론은 정상입니다.",
            "77 호기는 정상입니다.",
            "Vehicle-77 is fine.",
            "UAV77 is fine.",
            "drone77 is fine.",
            "sys 77 is fine.",
            "sysid가 77인 기체는 정상입니다.",
            "№77 기체는 정상입니다.",
            "No 77 기체는 정상입니다.",
            "77번 비행기는 정상입니다.",
            "77번 항공기는 정상입니다.",
            "77번 UAV는 정상입니다.",
            "77번 멀티콥터는 정상입니다.",
            "기체 77번은 정상입니다.",
            "드론 77번은 정상입니다.",
            "77번은 정상입니다.",
            "ID 77 기체는 정상입니다.",
            "77번 기체는 정상입니다.",
            "77호기는 정상입니다.",
            "77 기체는 정상입니다.",
            "칠십칠 번 기체는 정상입니다.",
            "일흔일곱 번 기체는 정상입니다.",
            "삼 번 기체는 정상입니다.",
        ] {
            assert_eq!(
                evidence.prose(text),
                Err(EvidenceProblem::PlainVehicleName),
                "{text}"
            );
        }
        for text in [
            "이번 기체는 정상입니다.",
            "세 번 기체를 확인했습니다.",
            "1번 항목을 보세요.",
            "3번 웨이포인트를 지났습니다.",
            "기체 2대가 연결되어 있습니다.",
            "기체 2대 모두 정상입니다.",
            "기체의 3번 모터를 보세요.",
            "드론 2대",
            "기체는 77%입니다.",
        ] {
            assert!(
                evidence.prose(text).is_ok(),
                "{text}: {:?}",
                evidence.prose(text)
            );
        }
        assert_eq!(
            evidence.prose("두 번 기체를 확인했습니다."),
            Err(EvidenceProblem::UnknownNumbers {
                numbers: vec!["2".to_owned()]
            }),
            "두 번 before a vehicle and an object particle is a count, checked as one"
        );
    }

    /// A Sino-Korean numeral is a number when it has 십, 백 or 천, or a counter follows it.
    #[test]
    fn sino_korean_numerals_are_numbers() {
        let evidence = probe_rows();
        for text in [
            "위성 십삼 개",
            "위성 육 개",
            "고도 삼십 미터",
            "배터리 사십이 퍼센트",
            "위성 십삼개",
            "구십 분 비행",
        ] {
            assert!(
                evidence.prose(text).is_err(),
                "{text:?} gave {:?}",
                evidence.prose(text)
            );
        }
        assert!(
            evidence.prose("배터리 칠십칠 퍼센트입니다.").is_ok(),
            "77 is in the rows"
        );
        for text in [
            "일정을 확인하세요.",
            "이상 없습니다.",
            "사용 중입니다.",
            "오류가 없습니다.",
            "구간을 지났습니다.",
            "십자 모양입니다.",
            "천천히 내려 주세요.",
            "이 시간에는 비행하지 마세요.",
            "구분해서 보세요.",
            "사회적 거리",
            "만약 끊기면 다시 연결하세요.",
            "백업을 확인하세요.",
        ] {
            assert!(
                evidence.prose(text).is_ok(),
                "{text}: {:?}",
                evidence.prose(text)
            );
        }
    }

    /// The verifier's realistic replies. None of them says a number the rows do not hold.
    #[test]
    fn realistic_replies_pass() {
        let evidence = probe_rows();
        for text in [
            "{{vehicle:3}}는 배터리 77%, 위성 12개로 정상 비행 중입니다.",
            "{{vehicle:4}}는 지상에 있고 배터리가 41%입니다.",
            "현재 기체 2대가 연결되어 있습니다.",
            "{{vehicle:3}}의 고도는 35.2 m입니다.",
            "{{vehicle:4}}의 배터리가 41%로 낮은 편이니 비행 전에 한번 확인해 보세요.",
            "경보 2건이 있습니다. 한번 살펴보겠습니다.",
            "두 기체 모두 위성이 충분합니다.",
            "{{vehicle:3}}는 LOITER 모드입니다.",
            "{{vehicle:3}}와 {{vehicle:4}} 모두 링크 품질이 양호합니다.",
            "{{vehicle:4}}의 링크 품질은 98%입니다.",
            "{{vehicle:3}}의 전압은 22.8V입니다.",
            "둘 다 이상 없습니다.",
            "하나씩 점검해 보세요.",
            "{{vehicle:3}}가 {{vehicle:4}}보다 배터리가 많습니다.",
            "{{vehicle:3}}는 이륙 후 한 번도 경보가 없었습니다.",
            "임무 3개가 등록되어 있습니다.",
            "{{vehicle:4}}는 위성 9개로 GPS 상태가 좋습니다.",
            "한번 더 확인해 주세요.",
            "배터리가 가장 낮은 기체는 {{vehicle:4}}(41%)입니다.",
            "다시 한번 확인 부탁드립니다.",
            "{{vehicle:4}}의 배터리를 한번 점검하시길 권장드립니다.",
            "{{vehicle:3}}는 고도 35.2 m에서 LOITER 중이고, {{vehicle:4}}는 고도 0 m로 착륙 상태입니다.",
            "두 대 모두 경보는 없습니다.",
            "{{vehicle:4}} 배터리 41%: 교체를 권합니다.",
            "{{vehicle:4}}의 배터리가 41%이니 한번 확인해 주시기 바랍니다.",
            "{{vehicle:3}}는 위성 12개를 잡고 있어 한 번 더 점검할 필요는 없습니다.",
            "첫 번째로 {{vehicle:4}}의 배터리를 확인하세요.",
        ] {
            assert!(
                evidence.prose(text).is_ok(),
                "{text}: {:?}",
                evidence.prose(text)
            );
        }
    }

    /// A Korean number in two parts is one number: "1만5천" is 15000.
    #[test]
    fn korean_numbers_in_parts_read_whole() {
        let evidence = evidence(json!([
            { "source_id": "x", "fields": { "a": 1, "b": 10000, "c": 5000 } },
        ]));
        for text in ["고도 1만5천 m", "고도 1만 5천 m", "고도 1만5000 m"] {
            assert!(evidence.prose(text).is_err(), "{text}");
        }
        assert!(evidence.prose("위성 1만큼 잡힙니다.").is_ok());
    }
}
