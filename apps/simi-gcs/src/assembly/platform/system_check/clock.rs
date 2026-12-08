//! Whether the OS keeps the clock synchronized. Windows asks `w32tm`, Linux `timedatectl`.

use serde_json::{Value, json};

use super::{CheckCode, CheckResult};

#[cfg(windows)]
pub async fn read() -> CheckResult {
    match super::run_tool("w32tm", &["/query", "/status"]).await {
        Ok(text) => from_w32tm(&text),
        Err(error) => {
            tracing::warn!(%error, "w32tm could not answer");
            CheckResult::new(
                CheckCode::ClockUnsynced,
                json!({ "reason": "time_service_stopped" }),
            )
        }
    }
}

#[cfg(target_os = "linux")]
pub async fn read() -> CheckResult {
    match super::run_tool(
        "timedatectl",
        &["show", "--property=NTPSynchronized", "--value"],
    )
    .await
    {
        Ok(text) => from_timedatectl(&text),
        Err(error) => {
            tracing::warn!(%error, "timedatectl could not answer");
            CheckResult::new(
                CheckCode::ClockUnknown,
                json!({ "reason": "timedatectl_unavailable" }),
            )
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub async fn read() -> CheckResult {
    CheckResult::new(
        CheckCode::ClockUnknown,
        json!({ "reason": "unsupported_os" }),
    )
}

/// The first line is the leap indicator in every language, `<label>: <n>(<words>)`. 3 means
/// not synchronized.
#[cfg_attr(not(windows), allow(dead_code))]
fn from_w32tm(text: &str) -> CheckResult {
    let leap = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| line.split_once(':'))
        .and_then(|(_, value)| value.trim().chars().next())
        .and_then(|digit| digit.to_digit(10));
    match leap {
        Some(0..=2) => CheckResult::new(CheckCode::ClockSynced, Value::Null),
        Some(3) => CheckResult::new(CheckCode::ClockUnsynced, Value::Null),
        _ => CheckResult::new(
            CheckCode::ClockUnknown,
            json!({ "reason": "unreadable_answer" }),
        ),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn from_timedatectl(text: &str) -> CheckResult {
    match text.trim() {
        "yes" => CheckResult::new(CheckCode::ClockSynced, Value::Null),
        "no" => CheckResult::new(CheckCode::ClockUnsynced, Value::Null),
        _ => CheckResult::new(
            CheckCode::ClockUnknown,
            json!({ "reason": "unreadable_answer" }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w32tm_in_any_language() {
        let english = "Leap Indicator: 0(no warning)\nStratum: 4 (secondary reference)\n";
        let korean = "윤초 표시기: 3(동기화 안 됨)\n계층: 0 (지정되지 않음)\n";
        assert_eq!(from_w32tm(english).code, CheckCode::ClockSynced);
        assert_eq!(from_w32tm(korean).code, CheckCode::ClockUnsynced);
        assert_eq!(from_w32tm("").code, CheckCode::ClockUnknown);
    }

    #[test]
    fn timedatectl_answers() {
        assert_eq!(from_timedatectl("yes\n").code, CheckCode::ClockSynced);
        assert_eq!(from_timedatectl("no\n").code, CheckCode::ClockUnsynced);
        assert_eq!(from_timedatectl("").code, CheckCode::ClockUnknown);
    }
}
