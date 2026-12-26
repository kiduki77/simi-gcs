//! The answer of `GET /api/platform/v1/upgrade-check`, read with an allowlist. The server's
//! types live in `simi-gcs`; `tests/fixtures/upgrade-check/` is the shared contract.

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

/// Not a well-formed answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadAnswer {
    pub detail: String,
}

/// Reads one reply. Anything but a 200 with a known verdict is a [`BadAnswer`].
pub fn parse_check(_status: u16, _body: &[u8]) -> Result<Verdict, BadAnswer> {
    todo!("G8-06: parse the upgrade check")
}
