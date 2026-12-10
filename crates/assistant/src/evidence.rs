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
//! The operator reads glyphs, so the model's text is first made readable: direction controls and
//! combining marks withhold it, characters that show as nothing are dropped, compatibility forms
//! are folded ("１" as "1"), and every space and dash is written plainly. Every check runs on
//! that text, and that text is what the operator sees. A number written in groups ("1,000") is
//! read as one, and so is a Korean magnitude after digits ("1만" is 10000).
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
//! "3번" is "number 3" and "3 times", "기체 3번" is "vehicle 3" and "the vehicle, 3 times". The
//! forms only a token makes, "3번 기체", "3호기" and "vehicle 3", withhold the text whatever their
//! number, since some unrelated row may hold it. Once the tokens are taken out, every number
//! left is a value and passes only as a number some row holds.
//!
//! The length of a list a tool returned passes before a counter word or next to a name, when the
//! name is that list's: "기체 2대" for `vehicles`, "임무가 2개" for `missions`, "2 missions".
//!
//! Number words are numbers too, checked as digits: before a counter ("세 번", "스물세 개",
//! "두 배", "다섯 시 반"), on their own ("하나", "둘이", "셋째"), and in English ("three",
//! "twice", "third", "dozen"). A glued "한번" is the adverb "just" only when the verb right
//! after it asks or offers ("한번 확인해 보세요", "한번 살펴보겠습니다"); anywhere else it is a
//! count. "3시 방향" is a bearing, a value, not a time of day.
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
    /// Characters that change how the text reads without showing as themselves: direction
    /// controls and combining marks, as `U+202E`.
    HiddenCharacters { characters: Vec<String> },
    /// Plain text in the form only a token may produce: "3번 기체", "3호기", "vehicle 3".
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
/// Marks that may close around a token before its particle: `**{{vehicle:3}}**는`.
const CLOSING_MARKS: &[char] = &[
    '*', '_', '~', '`', '"', '\'', ')', ']', '」', '』', '’', '”',
];
/// Emphasis marks that show nothing themselves, so a digit beyond them still joins the token.
const EMPHASIS_MARKS: &[char] = &['*', '_', '~', '`'];
/// Direction controls reorder what the operator sees: "\u{202E}51\u{202C}" shows as "15".
static DIRECTION_CONTROL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\u{061C}\u{200E}\u{200F}\u{202A}-\u{202E}\u{2066}-\u{2069}]")
        .expect("valid regex")
});
/// Characters that show as nothing: format controls such as U+200B, Hangul fillers, variation
/// selectors ("⚠\u{FE0F}"), and control characters but tab and line ends.
static INVISIBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{Default_Ignorable_Code_Point}\p{Cf}[\p{Cc}--[\t\n\r]]]").expect("valid regex")
});
static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{M}").expect("valid regex"));
static SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Zs}").expect("valid regex"));
static LINE_BREAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u{2028}\u{2029}]").expect("valid regex"));
/// Dashes and minus signs, each read as `-`.
static DASH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{Pd}\u{2212}\u{02D7}\u{2796}]").expect("valid regex"));
/// Marks that open a phrase, after which a token stands on its own. Braces are tokens.
static OPENING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^[\p{Ps}\p{Pi}"'&&[^{]]$"#).expect("valid regex"));
/// Unit signs whose compatibility form would lose what the operator reads: "㎡" would become
/// "m2", a 2 no row holds. Superscripts are kept for the same reason.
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
/// Plain text in a vehicle's form, which only a token may produce: "3번 기체", "3번기", "3호기",
/// "III호기", "#3 기체", "기체 #3", "vehicle 3", "sysid: 3".
static PLAIN_VEHICLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)
        (?:[0-9]+|(?i:[ivx]+))\s*(?:번\s*(?:기체|드론|비행체)|번기|호기)
        | (?i:\#|no\.)\s*[0-9]+\s*(?:기체|드론|비행체|호기)
        | (?:기체|드론|비행체)\s*(?i:\#|no\.)\s*[0-9]
        | (?i:\b(?:vehicle|drone|sysid|uav)\s*(?:\#|no\.|:)?\s*[0-9])",
    )
    .expect("valid regex")
});
/// The same with a Sino-Korean numeral: "삼호기", "삼 번 기체". "이번 기체" is "this vehicle".
static SINO_VEHICLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[^가-힣])([일이삼사오육칠팔구십백]+)\s*(?:번\s*(?:기체|드론|비행체)|번기|호기)",
    )
    .expect("valid regex")
});
/// Korean magnitudes written right after digits: "1만" is 10000.
const MAGNITUDES: &[(char, f64)] = &[('백', 1e2), ('천', 1e3), ('만', 1e4), ('억', 1e8)];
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
const SUPERSCRIPTS: &[char] = &['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'];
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
    /// bare number, with no digit right after it, and no brace left over around it. The text around the
    /// tokens must then pass [`Evidence::text_problem`].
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
        if left.contains("{{") || left.contains("}}") {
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
    /// it is in the rows. Nothing in plain prose names a vehicle, so a vehicle's form is refused
    /// whatever its number.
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
        let text = sweep(&text, &GROUPED, &mut missing, |caps, rest| {
            if rest.starts_with(|c: char| c.is_ascii_digit()) {
                return Verdict::Skip;
            }
            let number = caps[0].replace([',', ' ', '\t'], "");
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
        // Digits from other scripts, such as "１２" or "٣٢", cannot be checked, so they fail.
        // Superscripts stay for "m²", but not on a digit, where "1⁰" reads as 10.
        let unreadable =
            |c: char| c.is_numeric() && !c.is_ascii_digit() && !SUPERSCRIPTS.contains(&c);
        missing.extend(
            text.split(|c: char| !unreadable(c))
                .filter(|run| !run.is_empty())
                .map(str::to_owned),
        );
        missing.extend(text.char_indices().filter_map(|(at, c)| {
            let on_digit = text[..at]
                .chars()
                .next_back()
                .is_some_and(|before| before.is_ascii_digit() || SUPERSCRIPTS.contains(&before));
            (SUPERSCRIPTS.contains(&c) && on_digit).then(|| c.to_string())
        }));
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

/// `text` with each number word written in digits: "세 번" as "3 번", "다섯 시 반" as "5시
/// 30분", "셋째" as "3", "vehicle three" as "vehicle 3". A Korean numeral counts after no other
/// syllable, so "가세" and "리셋" stay words, and before a counter or on its own, so "세대" and
/// "둘러" do too. A glued "한번" counts unless a request follows it; "하나씩" and "둘 다" are
/// "one by one" and "both".
fn number_words_as_digits(text: &str) -> String {
    let counted = rewrite(text, &KOREAN_COUNT, |caps, before, after| {
        let (gap, counter) = (&caps[4], &caps[5]);
        let value = korean_value(caps.get(1), caps.get(2).or(caps.get(3)))?;
        let glued = gap.is_empty();
        let word = before.chars().next_back().is_some_and(is_hangul)
            || (glued && !GLUED_COUNTERS.contains(&counter))
            || (glued && &caps[0] == "한번" && is_request(after))
            || (counter == "대" && after.starts_with('비'))
            || (counter == "시" && !clock_ends(after, true));
        if word {
            return None;
        }
        Some(if counter == "시" {
            format!("{value}시")
        } else {
            format!("{value} {counter}")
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
            || (&caps[0] == "하나" && after.starts_with('씩'))
            || (&caps[0] == "둘"
                && after
                    .trim_start()
                    .strip_prefix('다')
                    .is_some_and(|rest| !rest.starts_with(is_hangul)));
        (!word).then(|| value.to_string())
    });
    let clock = rewrite(&alone, &HALF_PAST, |caps, _, after| {
        clock_ends(after, false).then(|| format!("{}시 30분", &caps[1]))
    });
    rewrite(&clock, &ENGLISH_NUMBER, |caps, _, _| {
        let word = caps[1].to_ascii_lowercase();
        let value = ENGLISH_NUMBERS.iter().find(|(name, _)| *name == word)?.1;
        Some(value.to_string())
    })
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
/// characters, or the characters that would make the two differ.
///
/// Direction controls and combining marks are refused: they change what an earlier character
/// shows as. Characters that show as nothing are dropped, so "1\u{200B}3" is checked as the
/// "13" it shows as. Compatibility forms are folded ("１" as "1", "．" as "."), every space as
/// " " and every dash or minus as "-".
fn readable(text: &str) -> Result<String, EvidenceProblem> {
    let code_points = |pattern: &Regex, text: &str| {
        let mut found = pattern
            .find_iter(text)
            .flat_map(|m| m.as_str().chars())
            .map(|c| format!("U+{:04X}", u32::from(c)))
            .collect::<Vec<_>>();
        found.sort();
        found.dedup();
        found
    };
    let text = text.nfc().collect::<String>();
    let controls = code_points(&DIRECTION_CONTROL, &text);
    if !controls.is_empty() {
        return Err(EvidenceProblem::HiddenCharacters {
            characters: controls,
        });
    }
    let mut folded = String::with_capacity(text.len());
    for c in text.chars() {
        match SQUARED_UNITS.iter().find(|(sign, _)| *sign == c) {
            Some((_, unit)) => folded.push_str(unit),
            None if SUPERSCRIPTS.contains(&c) => folded.push(c),
            None => folded.extend(std::iter::once(c).nfkc()),
        }
    }
    let folded = INVISIBLE.replace_all(&folded, "");
    let marks = code_points(&MARK, &folded);
    if !marks.is_empty() {
        return Err(EvidenceProblem::HiddenCharacters { characters: marks });
    }
    let text = SPACE.replace_all(&folded, " ");
    let text = LINE_BREAK.replace_all(&text, "\n");
    Ok(DASH.replace_all(&text, "-").into_owned())
}

/// Whether a token may follow `before`, the readable text before it: at the start, after an
/// opening mark, or after white space that does not end a bare number. Anything else would
/// join the rendered "N번 기체" to its neighbour: "1{{vehicle:3}}" reads "13번 기체", and so does
/// "1 {{vehicle:3}}" when the space was a thin one, "KARI-{{vehicle:3}}" reads "KARI-3번 기체"
/// and "1만{{vehicle:3}}" reads 10003. A line break counts as white space, since a renderer may
/// show it as one. Emphasis marks show nothing and are looked past.
fn stands_after(before: &str) -> bool {
    let before = before.trim_end_matches(EMPHASIS_MARKS);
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
        Some(c) => OPENING.is_match(c.encode_utf8(&mut [0; 4])),
    }
}

/// Whether `after`, the text after a token, joins it: a digit, past emphasis marks, as in
/// "{{vehicle:4}}0%", or a brace.
fn joins_after(after: &str) -> bool {
    after.starts_with(['{', '}'])
        || after
            .trim_start_matches(EMPHASIS_MARKS)
            .starts_with(char::is_numeric)
}

/// Whether plain text names a vehicle in the form only a token may produce.
fn names_a_vehicle(text: &str) -> bool {
    PLAIN_VEHICLE.is_match(text)
        || SINO_VEHICLE.captures_iter(text).any(|caps| {
            let after = &text[caps.get(1).expect("numeral").end()..];
            !(&caps[1] == "이" && after.trim_start().starts_with('번'))
        })
}

/// The scale of the Korean magnitudes at the start of `rest`, the text right after a number,
/// and the text after them: "만 m" is 10000 and " m".
fn magnitude(rest: &str) -> (f64, &str) {
    let mut scale = 1.0;
    let mut rest = rest;
    while let Some((factor, tail)) = rest.chars().next().and_then(|c| {
        MAGNITUDES
            .iter()
            .find(|(word, _)| *word == c)
            .map(|&(_, factor)| (factor, &rest[c.len_utf8()..]))
    }) {
        scale *= factor;
        rest = tail;
    }
    (scale, rest)
}

/// `text` with the particle after each token in the form "N번 기체" takes: "은" as "는", "이" as
/// "가". Closing marks may stand between: `**{{vehicle:3}}**은`.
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
            numbers(evidence.text_problem("기체 77, 77회")),
            ["77"],
            "a sysid a row holds is no number either"
        );
        for text in [
            "3번 기체는 정상입니다.",
            "3번기",
            "3호기",
            "sysid 3",
            "vehicle #3",
        ] {
            assert_eq!(
                evidence.prose(text),
                Err(EvidenceProblem::PlainVehicleName),
                "{text}"
            );
        }
        for text in ["기체 3", "기체 7", "기체 3번 이륙했습니다."] {
            assert_eq!(numbers(evidence.text_problem(text)).len(), 1, "{text}");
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
            "둘째 기체",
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

    /// The operator reads glyphs, not code points. Each of these shows a number no row holds:
    /// "1\u{200B}{{vehicle:3}}" shows as "13번 기체", "전압 \u{202E}51\u{202C}V" as "15V".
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
            ("KARI\u{2011}7 {{vehicle:3}}", "KARI-7 3번 기체"),
            ("ＫＡＲＩ－７", "KARI-7"),
            ("전압 51V\u{200B}", "전압 51V"),
            ("⚠\u{FE0F} {{vehicle:3}} 위성 1개", "⚠ 3번 기체 위성 1개"),
            ("1. {{vehicle:3}}는 정상", "1. 3번 기체는 정상"),
            ("「{{vehicle:3}}」", "「3번 기체」"),
            ("\"{{vehicle:3}}\"", "\"3번 기체\""),
            ("\n{{vehicle:3}}", "\n3번 기체"),
            ("면적 1㎡", "면적 1m²"),
            ("**{{vehicle:3}}**은 정상", "**3번 기체**는 정상"),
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
            "Vehicle #77",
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
            "#3 기체",
            "No.3 기체",
            "기체 #3",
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
}
