//! Reads with retries: at most [`READ_BURST`] names asked at once, each up to [`PARAM_TRIES`]
//! times. A read refused because another request for the same name is in flight waits and asks
//! again without spending a try.

use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use ops_api::{LinkUnavailable, ParamError, ParamName, Sysid};
use simi_mavlink::ParamValue;
use tokio::time::{Instant, sleep, timeout_at};

use super::{ReadSet, SafetyReader};

/// Tries per name. Each try is one ops-link read of up to 3 s.
pub const PARAM_TRIES: u32 = 3;
/// The most names asked at once (design Q13, appendix R-A21).
pub const READ_BURST: usize = 20;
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

/// How long one try keeps asking while another request for the name is in flight: ops-link's
/// own read timeout, within which that other request ends.
const IN_FLIGHT_TRY: Duration = Duration::from_secs(3);

/// Reads every name, each up to [`PARAM_TRIES`] times, through a sliding window of [`READ_BURST`]:
/// one ends, the next is asked. ArduPilot drops requests past a queue of twenty that every channel
/// shares (appendix R-A21). `until` bounds the whole call. The first failure in `names` order is
/// returned.
pub async fn read_names(
    reader: &dyn SafetyReader,
    sysid: Sysid,
    names: &[ParamName],
    until: Option<Instant>,
) -> Result<ReadSet, ReadFailure> {
    let mut reads: Vec<(usize, Result<ParamValue, ReadFailure>)> = stream::iter(0..names.len())
        .map(|at| async move { (at, read_one(reader, sysid, &names[at], until).await) })
        .buffer_unordered(READ_BURST)
        .collect()
        .await;
    reads.sort_by_key(|(at, _)| *at);
    let mut values = ReadSet::default();
    for (name, (_, read)) in names.iter().zip(reads) {
        values.0.insert(name.clone(), read?);
    }
    Ok(values)
}

async fn read_one(
    reader: &dyn SafetyReader,
    sysid: Sysid,
    name: &ParamName,
    until: Option<Instant>,
) -> Result<ParamValue, ReadFailure> {
    let fail = |cause| ReadFailure {
        name: name.clone(),
        cause,
    };
    let mut cause = ReadCause::NoResponse;
    for _ in 0..PARAM_TRIES {
        let started = Instant::now();
        loop {
            let asked = reader.read_param(sysid, name.clone());
            let answer = match until {
                Some(until) => match timeout_at(until, asked).await {
                    Ok(answer) => answer,
                    Err(_) => return Err(fail(ReadCause::Deadline)),
                },
                None => asked.await,
            };
            match answer {
                Ok(reading) => return Ok(reading.value),
                Err(ParamError::RequestInFlight) if started.elapsed() < IN_FLIGHT_TRY => {
                    sleep(IN_FLIGHT_PAUSE).await;
                }
                Err(ParamError::LinkUnavailable(reason)) => {
                    cause = ReadCause::Link(reason);
                    break;
                }
                Err(_) => {
                    cause = ReadCause::NoResponse;
                    break;
                }
            }
        }
    }
    Err(fail(cause))
}
