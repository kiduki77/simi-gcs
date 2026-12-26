//! The answer of `GET /api/platform/v1/upgrade-check`, read with an allowlist. The server's
//! types live in `simi-gcs`; `tests/fixtures/upgrade-check/` is the shared contract.

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Clear,
    /// Never empty `blockers` with `links_settling` false.
    Blocked {
        blockers: Vec<Blocker>,
        links_settling: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    pub sysid: u8,
    pub name: String,
    pub reason: Reason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Armed,
    ArmedUnknown,
    Stale,
    LinkLost,
}

impl Reason {
    const ALL: [(Reason, &'static str); 4] = [
        (Reason::Armed, "armed"),
        (Reason::ArmedUnknown, "armed_unknown"),
        (Reason::Stale, "stale"),
        (Reason::LinkLost, "link_lost"),
    ];

    fn parse(text: &str) -> Option<Reason> {
        Reason::ALL
            .iter()
            .find(|(_, name)| *name == text)
            .map(|(reason, _)| *reason)
    }

    pub fn as_str(self) -> &'static str {
        Reason::ALL
            .iter()
            .find(|(reason, _)| *reason == self)
            .map_or("armed_unknown", |(_, name)| name)
    }
}

/// Not a well-formed answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadAnswer {
    pub detail: String,
}

fn bad(detail: impl Into<String>) -> BadAnswer {
    BadAnswer {
        detail: detail.into(),
    }
}

/// Reads one reply. Anything but a 200 with a known verdict is a [`BadAnswer`].
pub fn parse_check(status: u16, body: &[u8]) -> Result<Verdict, BadAnswer> {
    if status != 200 {
        return Err(bad(format!("status {status}")));
    }
    let value: Value = serde_json::from_slice(body).map_err(|error| bad(error.to_string()))?;
    let object = value.as_object().ok_or_else(|| bad("not an object"))?;
    match object.get("verdict").and_then(Value::as_str) {
        Some("clear") if object.len() == 1 => Ok(Verdict::Clear),
        Some("blocked") => blocked(object),
        _ => Err(bad("unknown verdict or fields")),
    }
}

fn blocked(object: &Map<String, Value>) -> Result<Verdict, BadAnswer> {
    if object.len() != 3 {
        return Err(bad("unknown fields"));
    }
    let links_settling = object
        .get("links_settling")
        .and_then(Value::as_bool)
        .ok_or_else(|| bad("links_settling"))?;
    let blockers = object
        .get("blockers")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("blockers"))?
        .iter()
        .map(blocker)
        .collect::<Result<Vec<_>, _>>()?;
    if blockers.is_empty() && !links_settling {
        return Err(bad("blocked names nothing"));
    }
    Ok(Verdict::Blocked {
        blockers,
        links_settling,
    })
}

fn blocker(value: &Value) -> Result<Blocker, BadAnswer> {
    let object = value
        .as_object()
        .filter(|object| object.len() == 3)
        .ok_or_else(|| bad("blocker shape"))?;
    let sysid = object
        .get("sysid")
        .and_then(Value::as_u64)
        .and_then(|sysid| u8::try_from(sysid).ok())
        .filter(|sysid| *sysid != 0)
        .ok_or_else(|| bad("sysid"))?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("name"))?
        .to_owned();
    let reason = object
        .get("reason")
        .and_then(Value::as_str)
        .and_then(Reason::parse)
        .ok_or_else(|| bad("reason"))?;
    Ok(Blocker {
        sysid,
        name,
        reason,
    })
}

/// The blockers as the server sent them, for `upgrade_blocked` and `stuck` params.
pub fn blockers_json(blockers: &[Blocker]) -> Value {
    blockers
        .iter()
        .map(|blocker| {
            json!({
                "sysid": blocker.sysid,
                "name": blocker.name,
                "reason": blocker.reason.as_str(),
            })
        })
        .collect()
}
