//! The prose rule: model-written text holds no number and names a vehicle only by token.
//!
//! Closed by construction: the character allowlist, no ASCII digit, no Roman or look-alike run,
//! a vehicle only as a `{{vehicle:N}}` token for a vehicle known at turn start, and no registered
//! vehicle name. Number words are a best-effort deny list: a numeral is withheld in an unambiguous
//! form or before a counter, never because a word starts with a numeral syllable, and no list
//! exempts a word. The design lever `rule.py` implements the same steps.

use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::Fleet;
use crate::evidence::EvidenceProblem;

/// Stands for a rendered vehicle token while checking. Outside the allowlist, so prose cannot
/// hold it.
const MARK: char = '\u{E000}';
const PUNCTUATION: &str = ".,!?:;()[]'\"/-_{}";
const OPENING: &str = "\"'([";
const CLOSING: &[char] = &['"', '\'', ')', ']'];
/// Particles a model may write after "기체" in the form for a final consonant, and the form
/// "N번 기체" takes.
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
/// A gap holding one of these ends the phrase: runs across it are not neighbours.
const PHRASE_END: &str = ".!?,;\n";

const DIGIT: &str = "일이삼사오육칠팔구";
const ZERO: &str = "영공";
const MAGNITUDE: &str = "십백천";
const GROUP: &str = "만억";
/// Rarely a word alone or glued to a counter: 칠번, 삼차, 칠은.
const STRONG: &str = "삼육칠십억";
const ALONE_PARTICLES: &str =
    concat!("은 는 이 을 를 의 입니다 이다 이에요 이고 이며 ", "이나 쯤",);
const NATIVE_UNITS: &str = "하나 둘 셋 넷 다섯 여섯 일곱 여덟 아홉";
const NATIVE_DET: &str = "한 두 세 네 다섯 여섯 일곱 여덟 아홉";
/// The native units and determiners, longest first.
const NATIVE_UNITS_AND_DET: &str = "하나 다섯 여섯 일곱 여덟 아홉 둘 셋 넷 한 두 세 네";
/// Native tens, longest first.
const NATIVE_TENS: &str = "스물 스무 서른 마흔 예순 일흔 여든 아흔 열 쉰";
/// Numerals in every position, besides the native units.
const NUMERAL_WORDS: &str = concat!(
    "스물 서른 마흔 쉰 예순 일흔 여든 아흔 한두 한둘 ",
    "두세 두셋 서너 서넛 너덧 너더댓 두어 댓 열댓 ",
    "대여섯 예닐곱 일고여덟 여남은 첫째 둘째 셋째 넷째 ",
    "다섯째 여섯째 일곱째 여덟째 아홉째 열째 하루 이틀 ",
    "사흘 나흘 닷새 엿새 여드레 아흐레 열흘 보름 반 ",
    "절반 반절 반의반 갑절 곱절 정오 자정 제로 쓰리 ",
    "파이브 식스 세븐 에잇 에이트 나인 텐 일레븐 ",
    "트웰브 써틴 서틴 포틴 피프틴 식스틴 세븐틴 에이틴 ",
    "나인틴 트웬티 써티 서티 포티 피프티 식스티 세븐티 ",
    "에이티 나인티 헌드레드 사우전드 밀리언 빌리언 ",
    "더블 트리플 하프 퍼스트 세컨드 써드 서드",
);
/// Determiners that count whatever Hangul word follows across one space: 두 모터, 세 번.
const DET_ANY: &str = "두 세 스무 서너 두세 너덧 대여섯 예닐곱";
/// Also common words (한 did, 첫 first, 네 yes, 열 heat): they count only before a counter.
const DET_COUNTER: &str = "한 첫 네 열";
/// Counters after any numeral, glued or across one space, as whole one-syllable stems. Not 쪽,
/// 층 or 위: 한쪽, 한층, 팔 위에.
const COUNTERS_1: &str = "번호대개건회명곳배장주달년월일시분초살줄칸여";
/// Longer counters and units, matched as the start of the stem.
const COUNTERS_N: &str = concat!(
    "번째 호기 번기 개월 시간 주일 퍼센트 킬로미터 ",
    "킬로 센티미터 센티 밀리미터 미터 노트 피트 마일 ",
    "헤르츠 군데 바퀴 차례 볼트 암페어 와트 킬로그램 ",
    "그램 단위 분간 초간 일간 주간 년간 다스",
);
/// Counters that are whole stems only.
const COUNTERS_EXACT: &str = "가지 프로 단계";
/// Counters after a strong syllable, a multi-syllable numeral, or across a space only: 칠도,
/// 구 도, 삼차, 칠정도, 칠미만.
const COUNTERS_LOOSE: &str = concat!("도 차 급 할 등급 지점 채널 정도 미만 이상 이하 ", "초과",);
/// Units a weak syllable may be glued to: 오미터, 일주일. None of them starts an everyday word
/// after a Sino syllable, unlike 번, 대, 분, 건, 도.
const UNITS_GLUED: &str = concat!(
    "번째 호기 번기 개월 시간 주일 퍼센트 킬로미터 ",
    "센티미터 밀리미터 미터 노트 피트 마일 헤르츠 볼트 ",
    "암페어 와트 킬로그램 그램 분간 초간 일간 주간 ",
    "년간 바퀴 군데 차례",
);
/// After a bare 이 across one space: 이 퍼센트. Not 시간 (이 시간에), not 정도 (이 정도면).
const UNITS_KO: &str = concat!(
    "퍼센트 프로 미터 킬로미터 킬로 센티미터 볼트 ",
    "암페어 와트 초 분 노트 피트 마일",
);
const PARTICLE_LIST: &str = concat!(
    "은 는 이 가 을 를 의 도 만 과 와 로 으로 에 에서 ",
    "에게 께 한테 까지 부터 보다 처럼 마다 씩 뿐 째 쯤 ",
    "이나 나 이며 이고 입니다 이다 예요 이에요 인 이면 ",
    "이라 이라서 라서 였 이었 이라는 라는 밖에 조차 ",
    "마저 에는 에서는 으로는 까지는 만큼 이요 인데 랑 ",
    "이랑 하고",
);
/// [`PARTICLE_LIST`], longest first, listed order kept among equals.
static PARTICLES: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut particles: Vec<&str> = words(PARTICLE_LIST).collect();
    particles.sort_by_key(|p| std::cmp::Reverse(p.chars().count()));
    particles
});
const ENGLISH: &str = concat!(
    "zero one two three four five six seven eight nine ten eleven twelve ",
    "thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty ",
    "thirty forty fifty sixty seventy eighty ninety hundred thousand ",
    "million billion dozen once twice thrice first second third fourth ",
    "fifth sixth seventh eighth ninth tenth eleventh twelfth thirteenth ",
    "fourteenth fifteenth sixteenth seventeenth eighteenth nineteenth ",
    "twentieth thirtieth fortieth fiftieth sixtieth seventieth eightieth ",
    "ninetieth hundredth thousandth half quarter double triple single",
);
/// Uppercase runs that parse as Roman numerals but are common abbreviations.
const ROMAN_WORDS: &str = "CLI CI CV ML DC MD CD DL MC";
const LOOKALIKE: &str = "OolI";
/// Vehicle nouns inside a Hangul run, longest first.
const VEHICLE_KO: &str = concat!(
    "멀티로터 비행장치 비행체 비행기 항공기 무인기 ",
    "방제기 정찰기 기체 드론 헬기 콥터 호기 번기 쿼드 ",
    "헥사 옥토 장비 기기 유닛",
);
/// Vehicle nouns as whole ASCII words, a plural `s` allowed.
const VEHICLE_EN: &str = concat!(
    "vehicle drone uav uas aircraft copter quad quadcopter multicopter ",
    "hexacopter octocopter multirotor airframe rpa sysid id no unit",
);

static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([^{}]*)\}\}").expect("valid regex"));
static VEHICLE_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*vehicle\s*:\s*([0-9]{1,3})\s*$").expect("valid regex"));
static RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("[가-힣]+|[A-Za-z]+|[0-9]+|{MARK}")).expect("valid regex")
});
const SMALL: &str = "(?:[일이삼사오육칠팔구]?천)?(?:[일이삼사오육칠팔구]?백)?(?:[일이삼사오육칠팔구]?십)?[일이삼사오육칠팔구]?";
static POSITIONAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("^(?:{SMALL}억)?(?:{SMALL}만)?{SMALL}$")).expect("valid regex")
});
static DIGITS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("^[영공일이삼사오육칠팔구]+$").expect("valid regex"));
static DECIMAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        "^(?:{SMALL}|[영공일이삼사오육칠팔구]+)점[영공일이삼사오육칠팔구]+$"
    ))
    .expect("valid regex")
});
static ROMAN_UPPER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("^M{0,4}(CM|CD|D?C{0,3})(XC|XL|L?X{0,3})(IX|IV|V?I{0,3})$").expect("valid regex")
});
static ROMAN_LOWER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("^(x{0,3})(ix|iv|v?i{0,3})$").expect("valid regex"));

/// The text the operator sees, with each `{{vehicle:N}}` rendered as "N번 기체", or why it is
/// withheld. The first failing step decides the reason.
pub(crate) fn shown(text: &str, fleet: &Fleet) -> Result<String, EvidenceProblem> {
    let folded = readable(text)?;
    let (checked, shown) = tokens(&folded, fleet).ok_or(EvidenceProblem::UnknownVehicle)?;
    let runs = runs(&checked);
    let names = fleet.values().flatten();
    if names_a_vehicle(&checked, names) || plain_vehicle(&runs) {
        return Err(EvidenceProblem::PlainVehicleName);
    }
    let numeral = (0..runs.len()).any(|i| {
        let run = &runs[i];
        run.kind == Kind::Digits
            || ascii_numeral(&runs, i)
            || run.kind == Kind::Hangul
                && (numeral_word(run.text, false) || spaced_numeral(&runs, i))
    });
    if numeral {
        return Err(EvidenceProblem::NumberInProse);
    }
    Ok(shown)
}

fn is_hangul(c: char) -> bool {
    ('가'..='힣').contains(&c)
}

/// The words of a table: one string, words separated by single spaces.
fn words(table: &'static str) -> std::str::Split<'static, char> {
    table.split(' ')
}

fn has(table: &'static str, word: &str) -> bool {
    words(table).any(|w| w == word)
}

fn is_in(set: &str, s: &str) -> bool {
    let mut chars = s.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if set.contains(c))
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

/// NFKC, line breaks as `\n`, and only the allowed characters. Digits stay so that their reason
/// is `number_in_prose`.
fn readable(text: &str) -> Result<String, EvidenceProblem> {
    let folded: String = text.nfkc().collect();
    let folded = folded
        .replace("\r\n", "\n")
        .replace(['\r', '\u{85}', '\u{2028}', '\u{2029}'], "\n");
    let allowed = |c: char| {
        is_hangul(c)
            || c.is_ascii_alphanumeric()
            || c == ' '
            || c == '\n'
            || PUNCTUATION.contains(c)
    };
    if folded.chars().all(allowed) {
        Ok(folded)
    } else {
        Err(EvidenceProblem::UnsupportedCharacters)
    }
}

/// The checked text, with a [`MARK`] per token, and the shown text, with each token rendered.
/// `None` when a token is not a known vehicle standing alone, or a brace is left over.
fn tokens(text: &str, fleet: &Fleet) -> Option<(String, String)> {
    let mut checked = String::with_capacity(text.len());
    let mut shown = String::with_capacity(text.len());
    let mut last = 0;
    for token in TOKEN.captures_iter(text) {
        let whole = token.get(0).expect("whole match");
        let stands = text[..whole.start()]
            .chars()
            .next_back()
            .is_none_or(|c| c == ' ' || c == '\n' || OPENING.contains(c));
        let joins = text[whole.end()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '{' || c == '}');
        let sysid = VEHICLE_TOKEN
            .captures(&token[1])
            .and_then(|vehicle| vehicle[1].parse::<u8>().ok())
            .filter(|sysid| fleet.contains_key(sysid));
        let sysid = sysid.filter(|_| stands && !joins)?;
        checked.push_str(&text[last..whole.start()]);
        checked.push(MARK);
        shown.push_str(&text[last..whole.start()]);
        shown.push_str(&format!("{sysid}번 기체"));
        last = whole.end();
    }
    checked.push_str(&text[last..]);
    shown.push_str(&text[last..]);
    if checked.contains(['{', '}']) {
        return None;
    }
    Some((checked, fix_particles(shown)))
}

/// The particle after each rendered token in the form "기체" takes: "3번 기체는", not "3번 기체은".
fn fix_particles(mut shown: String) -> String {
    const NOUN: &str = "번 기체";
    for &(written, fits) in VOWEL_PARTICLES {
        let mut out = String::with_capacity(shown.len());
        let mut rest = shown.as_str();
        while let Some(at) = rest.find(NOUN) {
            let after_noun = at + NOUN.len();
            let closed = rest[after_noun..].trim_start_matches(CLOSING);
            let marks_end = rest.len() - closed.len();
            match closed.strip_prefix(written) {
                Some(tail) if written == "으로" || !tail.starts_with(is_hangul) => {
                    out.push_str(&rest[..marks_end]);
                    out.push_str(fits);
                    rest = tail;
                }
                _ => {
                    out.push_str(&rest[..after_noun]);
                    rest = &rest[after_noun..];
                }
            }
        }
        out.push_str(rest);
        shown = out;
    }
    shown
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Hangul,
    Ascii,
    Digits,
    /// A token, with the particles glued after it.
    Vehicle,
}

#[derive(Debug, Clone, Copy)]
struct Run<'a> {
    kind: Kind,
    text: &'a str,
    /// The text between the previous run and this one.
    gap: &'a str,
}

/// The checked text as runs, each with the gap before it. A particle-only Hangul run glued to a
/// token belongs to the token; glued 일, the copula, is a particle there.
fn runs(text: &str) -> Vec<Run<'_>> {
    let mut out: Vec<Run<'_>> = Vec::new();
    let mut last = 0;
    for found in RUN.find_iter(text) {
        let s = found.as_str();
        let first = s.chars().next().expect("a run is not empty");
        let kind = match first {
            MARK => Kind::Vehicle,
            c if is_hangul(c) => Kind::Hangul,
            c if c.is_ascii_digit() => Kind::Digits,
            _ => Kind::Ascii,
        };
        let gap = &text[last..found.start()];
        last = found.end();
        if let Some(token) = out.last_mut() {
            let bare_token = token.kind == Kind::Vehicle && token.text.chars().eq([MARK]);
            let glued = kind == Kind::Hangul
                && gap.is_empty()
                && bare_token
                && (particle_only(s) || s.strip_prefix('일').is_some_and(particle_only));
            if glued {
                let start = found.start() - token.text.len();
                token.text = &text[start..found.end()];
                continue;
            }
        }
        out.push(Run { kind, text: s, gap });
    }
    out
}

/// A vehicle run with a particle after its noun ({{vehicle:3}}는, 기체를) is not followed by its
/// own number.
fn carries_particle(run: &Run<'_>) -> bool {
    match run.kind {
        Kind::Vehicle => !run.text.chars().eq([MARK]),
        Kind::Hangul => stems(run.text).len() > 1,
        _ => false,
    }
}

/// The word and what is left after taking off up to three particles, longest first.
fn stems(word: &str) -> Vec<&str> {
    let mut out = vec![word];
    let mut w = word;
    for _ in 0..3 {
        let Some(p) = PARTICLES
            .iter()
            .find(|p| w.ends_with(*p) && w.len() > p.len())
        else {
            break;
        };
        w = &w[..w.len() - p.len()];
        out.push(w);
    }
    out
}

fn particle_only(mut s: &str) -> bool {
    while !s.is_empty() {
        let Some(p) = PARTICLES.iter().find(|p| s.ends_with(*p)) else {
            return false;
        };
        s = &s[..s.len() - p.len()];
    }
    true
}

/// A Sino numeral of two or more syllables: positional with a magnitude (칠십칠, 삼백, 천만), a
/// decimal (영점삼), a digit string of three or more (공공칠), or of two with a strong digit
/// (칠칠). Two weak digits are everyday words: 사이, 오일, 일일, 공사, 영구.
fn sino_number(s: &str) -> bool {
    if chars(s) < 2 {
        return false;
    }
    if POSITIONAL.is_match(s)
        && s.chars()
            .any(|c| MAGNITUDE.contains(c) || GROUP.contains(c))
    {
        return true;
    }
    if DECIMAL.is_match(s) {
        return true;
    }
    DIGITS.is_match(s) && (chars(s) >= 3 || s.chars().any(|c| STRONG.contains(c)))
}

/// A word of Sino numeral syllables that reads as a number before a counter, even when it is
/// malformed or two weak digits: 구구 퍼센트, 십십 미터. Not 공백 (공 before a magnitude).
fn sino_like(s: &str) -> bool {
    chars(s) >= 2
        && (DIGITS.is_match(s)
            || s.chars()
                .all(|c| DIGIT.contains(c) || MAGNITUDE.contains(c) || GROUP.contains(c)))
}

fn is_sino(c: char) -> bool {
    DIGIT.contains(c) || ZERO.contains(c) || MAGNITUDE.contains(c) || GROUP.contains(c)
}

/// One of [`COUNTERS_1`] or [`COUNTERS_EXACT`] exactly, a stem that starts with a
/// [`COUNTERS_N`] entry, or with `loose`, one of [`COUNTERS_LOOSE`] exactly.
fn counter(rest: &str, loose: bool) -> bool {
    is_in(COUNTERS_1, rest)
        || has(COUNTERS_EXACT, rest)
        || words(COUNTERS_N).any(|c| rest.starts_with(c))
        || loose && has(COUNTERS_LOOSE, rest)
}

/// The native numeral `s` starts with: tens, a unit or determiner, or both.
fn native_prefix(s: &str) -> &str {
    for tens in words(NATIVE_TENS).chain([""]) {
        let Some(rest) = s.strip_prefix(tens) else {
            continue;
        };
        if let Some(unit) = words(NATIVE_UNITS_AND_DET).find(|u| rest.starts_with(*u)) {
            return &s[..tens.len() + unit.len()];
        }
        if !tens.is_empty() {
            return tens;
        }
    }
    ""
}

/// Whether a stem is a numeral. `strict` (next to a vehicle) also reads a weak syllable glued to
/// a one-syllable counter as a numeral: 이번 기체 may be vehicle two.
fn numeral_stem(s: &str, strict: bool) -> bool {
    if has(NUMERAL_WORDS, s) || has(NATIVE_UNITS, s) || sino_number(s) {
        return true;
    }
    for (k, (at, _)) in s.char_indices().enumerate().skip(1) {
        let (head, rest) = s.split_at(at);
        if !head.chars().next_back().is_some_and(is_sino) {
            break;
        }
        let one = k == 1;
        if !one && counter(rest, true) && sino_number(head) {
            return true;
        }
        if one
            && STRONG.contains(head)
            && (counter(rest, true) || rest.chars().next().is_some_and(|c| COUNTERS_1.contains(c)))
        {
            return true;
        }
        if one && words(UNITS_GLUED).any(|u| rest.starts_with(u)) {
            return true;
        }
        if one && strict && counter(rest, false) {
            return true;
        }
    }
    let n = native_prefix(s);
    if !n.is_empty() {
        if n == s && chars(n) >= 2 && !has(DET_ANY, n) && !has(DET_COUNTER, n) {
            return true;
        }
        if n != s && counter(&s[n.len()..], false) {
            return true;
        }
    }
    if let Some(rest) = s.strip_prefix('첫')
        && !rest.is_empty()
        && counter(rest, false)
    {
        return true;
    }
    s.strip_prefix('제')
        .is_some_and(|rest| chars(rest) >= 2 && numeral_stem(rest, false))
}

fn numeral_word(word: &str, strict: bool) -> bool {
    if stems(word).iter().any(|stem| numeral_stem(stem, strict)) {
        return true;
    }
    // A strong syllable alone, bare or with a case particle: 칠, 칠은. Not 삼가.
    STRONG.chars().any(|c| {
        word.strip_prefix(c)
            .is_some_and(|rest| rest.is_empty() || has(ALONE_PARTICLES, rest))
    })
}

fn bare_sino(s: &str) -> bool {
    let mut chars = s.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if is_sino(c))
}

/// A one-syllable stem that is a Sino digit or zero.
fn sino_digit(s: &str) -> bool {
    is_in(DIGIT, s) || is_in(ZERO, s)
}

/// A bare 이 before a Hangul word that is not a counter: 이 상태, 이 기체.
fn demonstrative(rs: &[Run<'_>], i: usize) -> bool {
    let Some(next) = rs.get(i + 1) else {
        return false;
    };
    rs[i].text == "이"
        && next.gap == " "
        && next.kind == Kind::Hangul
        && !stems(next.text).iter().any(|st| counter(st, true))
}

/// 한 after an object particle is the verb 하다: 점검을 한 뒤, 보정을 한 기체.
fn verb_han(rs: &[Run<'_>], i: usize) -> bool {
    rs[i].text == "한"
        && i > 0
        && rs[i].gap == " "
        && rs[i - 1].kind == Kind::Hangul
        && rs[i - 1].text.ends_with(['을', '를'])
}

/// A word that counts the word after it across one space, or a Sino digit read digit by digit
/// across a space, `.` or `-`.
fn spaced_numeral(rs: &[Run<'_>], i: usize) -> bool {
    let Run { kind, text: s, .. } = rs[i];
    let Some(next) = rs.get(i + 1) else {
        return false;
    };
    if kind != Kind::Hangul || !matches!(next.gap, " " | "." | "-") {
        return false;
    }
    let next_stems = if next.kind == Kind::Hangul {
        stems(next.text)
    } else {
        Vec::new()
    };
    let next_digit = next.kind == Kind::Hangul && next_stems.iter().any(|st| sino_digit(st));
    if next.gap != " " {
        return bare_sino(s) && !is_in(MAGNITUDE, s) && !is_in(GROUP, s) && next_digit;
    }
    let counted = next.kind == Kind::Hangul && next_stems.iter().any(|st| counter(st, true));
    if has(DET_ANY, s) {
        return matches!(next.kind, Kind::Hangul | Kind::Vehicle);
    }
    if has(DET_COUNTER, s) {
        return counted && !verb_han(rs, i);
    }
    if s == "이" {
        return next.kind == Kind::Hangul && next_stems.iter().any(|st| UNITS_KO.contains(st));
    }
    if bare_sino(s) || sino_like(s) {
        return counted || sino_digit(s) && next_digit;
    }
    false
}

fn roman(s: &str) -> bool {
    if has(ROMAN_WORDS, s) || s.len() < 2 {
        return false;
    }
    let upper = s.bytes().all(|b| b.is_ascii_uppercase());
    let lower = s.bytes().all(|b| b.is_ascii_lowercase());
    upper && ROMAN_UPPER.is_match(s) || lower && ROMAN_LOWER.is_match(s)
}

/// A number word or a run made only of number words: seventyseven, twentyone.
fn english_number(s: &str) -> bool {
    let w = s.to_ascii_lowercase();
    if w.is_empty() {
        return false;
    }
    let mut ok = vec![false; w.len() + 1];
    ok[0] = true;
    for end in 1..=w.len() {
        ok[end] = (end.saturating_sub(11)..end).any(|k| ok[k] && has(ENGLISH, &w[k..end]));
    }
    ok[w.len()]
}

fn ascii_numeral(rs: &[Run<'_>], i: usize) -> bool {
    let Run { kind, text: s, .. } = rs[i];
    if kind != Kind::Ascii {
        return false;
    }
    if english_number(s) || roman(s) || s.len() >= 2 && s.chars().all(|c| LOOKALIKE.contains(c)) {
        return true;
    }
    // A single Roman or look-alike letter before a counter: I개, V 번.
    match rs.get(i + 1) {
        Some(next) if s.len() == 1 && "IVXLCDMOl".contains(s) => {
            next.kind == Kind::Hangul
                && matches!(next.gap, "" | " ")
                && stems(next.text).iter().any(|st| counter(st, true))
        }
        _ => false,
    }
}

fn vehicle_noun(run: &Run<'_>) -> bool {
    match run.kind {
        Kind::Vehicle => true,
        Kind::Hangul => words(VEHICLE_KO).any(|n| run.text.contains(n)),
        Kind::Ascii => {
            let w = run.text.to_ascii_lowercase();
            has(VEHICLE_EN, &w) || w.strip_suffix('s').is_some_and(|one| has(VEHICLE_EN, one))
        }
        Kind::Digits => false,
    }
}

/// A numeral glued inside a vehicle run: 칠번드론, 삼드론, 드론칠이, 기체삼번이.
fn glued_numeral(s: &str) -> bool {
    let Some((at, noun)) = words(VEHICLE_KO).find_map(|n| s.find(n).map(|at| (at, n))) else {
        return false;
    };
    let (before, after) = (&s[..at], &s[at + noun.len()..]);
    if !before.is_empty()
        && (bare_sino(before)
            || numeral_stem(before, true)
            || has(NATIVE_DET, before)
            || has(DET_COUNTER, before))
    {
        return true;
    }
    !after.is_empty()
        && !particle_only(after)
        && stems(after)
            .iter()
            .any(|st| bare_sino(st) || numeral_stem(st, true))
}

/// Next to a vehicle noun or token: digits, a numeral (strict), a lone letter, a Roman,
/// look-alike or English numeral, a bare determiner, or any one-syllable Sino stem.
fn number_like(rs: &[Run<'_>], j: usize, vehicle_at: usize) -> bool {
    let Run { kind, text: s, .. } = rs[j];
    match kind {
        Kind::Digits => true,
        Kind::Ascii if s.len() == 1 => {
            let after = rs.get(j + 1);
            let axis = after.is_some_and(|a| {
                a.kind == Kind::Hangul && a.gap.is_empty() && a.text.starts_with('축')
            });
            let slash = after.is_some_and(|a| a.gap.starts_with('/'));
            let article = s == "a" && vehicle_at == j + 1;
            !(axis || slash || article)
        }
        Kind::Ascii => ascii_numeral(rs, j),
        Kind::Hangul => {
            if demonstrative(rs, j) || verb_han(rs, j) {
                return false;
            }
            has(NATIVE_DET, s)
                || has(DET_COUNTER, s)
                || has(DET_ANY, s)
                || numeral_word(s, true)
                || spaced_numeral(rs, j)
                || stems(s).iter().any(|st| bare_sino(st))
        }
        Kind::Vehicle => false,
    }
}

/// A vehicle run with a numeral glued inside it, or next to a number-like run in the same
/// phrase.
fn plain_vehicle(rs: &[Run<'_>]) -> bool {
    rs.iter().enumerate().any(|(i, run)| {
        if !vehicle_noun(run) {
            return false;
        }
        if run.kind == Kind::Hangul && glued_numeral(run.text) {
            return true;
        }
        let before = i.checked_sub(1);
        let after = (!carries_particle(run)).then_some(i + 1);
        [before, after].into_iter().flatten().any(|j| {
            rs.get(j).is_some_and(|neighbour| {
                let gap = rs[i.max(j)].gap;
                neighbour.kind != Kind::Vehicle
                    && !gap.contains(|c| PHRASE_END.contains(c))
                    && number_like(rs, j, i)
            })
        })
    })
}

/// Where `needle` starts in `haystack`, overlaps included.
fn overlapping<'a>(haystack: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    let mut from = 0;
    std::iter::from_fn(move || {
        let start = from + haystack.get(from..)?.find(needle)?;
        from = start + haystack[start..].chars().next().map_or(1, char::len_utf8);
        Some(start)
    })
}

/// A registered name as prose would hold it: NFKC, white space as one space. `None` under two
/// characters.
fn name_form(name: &str) -> Option<String> {
    let folded: String = name.nfkc().collect();
    let folded = folded.split_whitespace().collect::<Vec<_>>().join(" ");
    (chars(&folded) >= 2).then_some(folded)
}

/// Whether the checked text holds a registered vehicle name as written. ASCII case is ignored,
/// and white space in the text matches as one space. An end of the name that is an ASCII letter
/// or digit must not touch another ASCII letter or digit, so Hangul glued to an ASCII name still
/// matches ("Hawk기체는"). A Hangul end needs no boundary, so a Hangul name of two or more
/// syllables matches as a substring ("독수리호가"). A name that holds a digit never matches prose
/// that shows, since such prose holds no digit.
fn names_a_vehicle<'a>(text: &str, names: impl Iterator<Item = &'a String>) -> bool {
    let text = text
        .split([' ', '\n'])
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let low = text.to_ascii_lowercase();
    names.filter_map(|name| name_form(name)).any(|form| {
        let want = form.to_ascii_lowercase();
        let ascii_end = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
        let (first, last) = (want.chars().next(), want.chars().next_back());
        overlapping(&low, &want).any(|start| {
            let end = start + want.len();
            let before_ok = !ascii_end(first) || !ascii_end(text[..start].chars().next_back());
            let after_ok = !ascii_end(last) || !ascii_end(text[end..].chars().next());
            before_ok && after_ok
        })
    })
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod verification_tests;
