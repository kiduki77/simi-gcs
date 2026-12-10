//! Reads with retries: every name asked at once, each up to [`PARAM_TRIES`] times. A read refused
//! because another request for the same name is in flight waits and asks again without spending
//! a try.

use std::time::Duration;

use ops_api::{LinkUnavailable, ParamName, Sysid};
use tokio::time::Instant;

use super::{ReadSet, SafetyReader};

/// Tries per name. Each try is one ops-link read of up to 3 s.
pub const PARAM_TRIES: u32 = 3;
/// The wait before a read refused as in flight is asked again.
pub const IN_FLIGHT_PAUSE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq)]
pub struct ReadFailure {
    pub name: ParamName,
    pub cause: ReadCause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadCause {
    NoResponse,
    Link(LinkUnavailable),
    /// `until` passed first.
    Deadline,
}

pub async fn read_names(
    _reader: &dyn SafetyReader,
    _sysid: Sysid,
    _names: &[ParamName],
    _until: Option<Instant>,
) -> Result<ReadSet, ReadFailure> {
    todo!()
}
