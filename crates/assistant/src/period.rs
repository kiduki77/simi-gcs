//! The turn's own evidence rows: the local time, the dates of any period the question names, and
//! the screen the question came from. The server resolves "지난주" to dates here, so a reply may
//! name those dates and still pass the evidence check unchanged.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use time::{Date, Duration, Month, OffsetDateTime};

use crate::evidence::EvidenceRow;
use crate::turn::ScreenContext;

const MAX_DAYS: i64 = 366;

/// A span of local days, both ends included, and the words that asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Period {
    pub asked: String,
    pub start: Date,
    pub end: Date,
}

impl Period {
    fn days(&self) -> i64 {
        (self.end - self.start).whole_days() + 1
    }
}

static RECENT_DAYS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:최근|지난)\s*([0-9]{1,3})\s*일|(?:last|past)\s+([0-9]{1,3})\s+days?")
        .expect("valid regex")
});
static RECENT_WEEKS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:최근|지난)\s*([0-9]{1,2})\s*주").expect("valid regex"));
static ONE_WEEK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"일주일|한\s*주(?:간|일)?").expect("valid regex"));
static CALENDAR_WEEK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(지지난|지난|저번|이번)\s*주|(last|this)\s+week").expect("valid regex")
});
static CALENDAR_MONTH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(지난|저번|이번)\s*달|(last|this)\s+month").expect("valid regex")
});
static DAY_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)오늘|어제|그저께|그제|\btoday\b|\byesterday\b").expect("valid regex")
});

fn monday_of(day: Date) -> Date {
    day - Duration::days(i64::from(day.weekday().number_days_from_monday()))
}

fn first_of_month(day: Date) -> Date {
    day.replace_day(1).expect("every month has a first day")
}

fn last_of_month(first: Date) -> Date {
    let next = match first.month() {
        Month::December => Date::from_calendar_date(first.year() + 1, Month::January, 1),
        month => Date::from_calendar_date(first.year(), month.next(), 1),
    };
    next.expect("the first of a month in range") - Duration::days(1)
}

fn ending_today(asked: &str, today: Date, days: i64) -> Option<Period> {
    (1..=MAX_DAYS).contains(&days).then(|| Period {
        asked: asked.to_owned(),
        start: today - Duration::days(days - 1),
        end: today,
    })
}

/// Every period `utterance` names, in the order found, without repeats.
pub fn periods(utterance: &str, today: Date) -> Vec<Period> {
    let mut found: Vec<Period> = Vec::new();
    for caps in RECENT_DAYS.captures_iter(utterance) {
        let days = caps
            .get(1)
            .or_else(|| caps.get(2))
            .expect("one group matches");
        found.extend(ending_today(
            &caps[0],
            today,
            days.as_str().parse().unwrap_or(0),
        ));
    }
    for caps in RECENT_WEEKS.captures_iter(utterance) {
        let weeks: i64 = caps[1].parse().unwrap_or(0);
        found.extend(ending_today(&caps[0], today, weeks * 7));
    }
    for m in ONE_WEEK.find_iter(utterance) {
        found.extend(ending_today(m.as_str(), today, 7));
    }
    for caps in CALENDAR_WEEK.captures_iter(utterance) {
        let back = match caps
            .get(1)
            .or_else(|| caps.get(2))
            .map(|m| m.as_str().to_lowercase())
        {
            Some(word) if word == "지지난" => 2,
            Some(word) if word == "이번" || word == "this" => 0,
            _ => 1,
        };
        let start = monday_of(today) - Duration::weeks(back);
        found.push(Period {
            asked: caps[0].to_owned(),
            start,
            end: start + Duration::days(6),
        });
    }
    for caps in CALENDAR_MONTH.captures_iter(utterance) {
        let this = first_of_month(today);
        let word = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map(|m| m.as_str().to_lowercase());
        let start = if matches!(word.as_deref(), Some("이번" | "this")) {
            this
        } else {
            first_of_month(this - Duration::days(1))
        };
        found.push(Period {
            asked: caps[0].to_owned(),
            start,
            end: last_of_month(start),
        });
    }
    for m in DAY_WORD.find_iter(utterance) {
        let back = match m.as_str().to_lowercase().as_str() {
            "오늘" | "today" => 0,
            "어제" | "yesterday" => 1,
            _ => 2,
        };
        let day = today - Duration::days(back);
        found.push(Period {
            asked: m.as_str().to_owned(),
            start: day,
            end: day,
        });
    }
    let mut unique: Vec<Period> = Vec::new();
    for period in found {
        if !unique
            .iter()
            .any(|seen| (seen.start, seen.end) == (period.start, period.end))
        {
            unique.push(period);
        }
    }
    unique
}

fn iso_date(date: Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

fn iso_offset(now: OffsetDateTime) -> String {
    let (hours, minutes, _) = now.offset().as_hms();
    let sign = if now.offset().is_negative() { '-' } else { '+' };
    format!(
        "{sign}{:02}:{:02}",
        hours.unsigned_abs(),
        minutes.unsigned_abs()
    )
}

fn iso_instant(now: OffsetDateTime) -> String {
    format!(
        "{}T{:02}:{:02}:{:02}{}",
        iso_date(now.date()),
        now.hour(),
        now.minute(),
        now.second(),
        iso_offset(now)
    )
}

fn row(source_id: String, fields: Value) -> EvidenceRow {
    let Value::Object(fields) = fields else {
        unreachable!("rows are built from object literals")
    };
    EvidenceRow { source_id, fields }
}

/// The rows every turn starts with. `now` is already in the operator's offset.
pub fn turn_rows(now: OffsetDateTime, utterance: &str, screen: &ScreenContext) -> Vec<EvidenceRow> {
    let mut rows = vec![row(
        "turn/now".to_owned(),
        json!({ "now": iso_instant(now), "utc_offset": iso_offset(now) }),
    )];
    for (n, period) in periods(utterance, now.date()).into_iter().enumerate() {
        rows.push(row(
            format!("turn/period/{}", n + 1),
            json!({
                "asked": period.asked,
                "start": iso_date(period.start),
                "end": iso_date(period.end),
                "days": period.days(),
            }),
        ));
    }
    let mut fields = Map::new();
    fields.insert("route".to_owned(), Value::from(screen.route()));
    if let Some(sysid) = screen.sysid {
        fields.insert("sysid".to_owned(), Value::from(sysid));
    }
    if let Some((device_id, sortie_id)) = screen.sortie_refs() {
        fields.insert("device_id".to_owned(), Value::from(device_id));
        fields.insert("sortie_id".to_owned(), Value::from(sortie_id));
    }
    rows.push(EvidenceRow {
        source_id: "turn/screen".to_owned(),
        fields,
    });
    rows
}

#[cfg(test)]
mod tests {
    use time::macros::date;

    use super::*;

    fn spans(utterance: &str, today: Date) -> Vec<(Date, Date)> {
        periods(utterance, today)
            .into_iter()
            .map(|period| (period.start, period.end))
            .collect()
    }

    #[test]
    fn named_periods_resolve_to_local_dates() {
        // 2026-10-28 is a Wednesday.
        let today = date!(2026 - 10 - 28);
        assert_eq!(
            spans("지난주 비행 몇 번?", today),
            [(date!(2026 - 10 - 19), date!(2026 - 10 - 25))]
        );
        assert_eq!(
            spans("지지난주는?", today),
            [(date!(2026 - 10 - 12), date!(2026 - 10 - 18))]
        );
        assert_eq!(
            spans("이번 주", today),
            [(date!(2026 - 10 - 26), date!(2026 - 11 - 01))]
        );
        assert_eq!(
            spans("최근 7일 동안", today),
            [(date!(2026 - 10 - 22), date!(2026 - 10 - 28))]
        );
        assert_eq!(
            spans("어제와 오늘", today),
            [
                (date!(2026 - 10 - 27), date!(2026 - 10 - 27)),
                (date!(2026 - 10 - 28), date!(2026 - 10 - 28))
            ]
        );
        assert_eq!(
            spans("지난달 소티", date!(2026 - 01 - 10)),
            [(date!(2025 - 12 - 01), date!(2025 - 12 - 31))]
        );
        assert_eq!(spans("최근 일주일", today), spans("최근 7일", today));
        assert!(spans("배터리 몇 퍼센트야?", today).is_empty());
        assert!(spans("최근 9999일", today).is_empty());
    }
}
