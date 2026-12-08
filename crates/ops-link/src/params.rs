//! Parameter reads, writes and full fetches. A PARAM_VALUE carries no request id: a read or write
//! is matched by vehicle and name, a fetch by vehicle and index, and every PARAM_VALUE goes to
//! both so neither starves the other. Each request answers only to a PARAM_VALUE from the link it
//! went out on, and a fetch asks again on that link.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use ops_api::{LinkId, ParamError, ParamName, ParamReading, Sysid};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavMessage, PARAM_REQUEST_LIST_DATA, PARAM_REQUEST_READ_DATA, PARAM_VALUE_DATA,
};
use simi_mavlink::{ParamConvention, ParamType, ParamValue};
use tokio::sync::oneshot;

use crate::ack::Flight;

/// A read or write without an answer this long fails with `NoResponse`.
pub const PARAM_TIMEOUT: Duration = Duration::from_secs(3);
/// A fetch that stops advancing asks again this often, at most [`LIST_MAX_RETRIES`] times in a
/// row. A fetch over a radio takes minutes, so only stalls end it early.
const LIST_RETRY: Duration = Duration::from_secs(2);
const LIST_MAX_RETRIES: u32 = 10;
const LIST_TIMEOUT: Duration = Duration::from_secs(300);
/// Missing indexes asked for per retry. Asking for all at once floods the link into more loss.
const MISSING_BURST: usize = 20;

pub(crate) type ParamReply = oneshot::Sender<Result<ParamReading, ParamError>>;
pub(crate) type ListReply = oneshot::Sender<Result<Vec<ParamReading>, ParamError>>;

#[derive(Debug, Clone, Copy)]
pub(crate) enum ParamOp {
    Read,
    /// The wire value sent. The echo must match it.
    Write {
        wire: f32,
    },
}

struct ParamWait {
    _flight: Flight,
    link: LinkId,
    sysid: Sysid,
    name: ParamName,
    op: ParamOp,
    convention: ParamConvention,
    deadline: Instant,
    /// A write's echo of another value that arrived while a fetch of the same vehicle ran. It
    /// may be the fetch's copy of the old value, so the write waits on for its own echo and
    /// reports this one only at the deadline.
    other_echo: Option<ParamValue>,
    reply: ParamReply,
}

struct ListFetch {
    _flight: Flight,
    link: LinkId,
    convention: ParamConvention,
    count: Option<u16>,
    values: BTreeMap<u16, ParamReading>,
    deadline: Instant,
    retry_at: Instant,
    attempts: u32,
    progress: (Option<u16>, usize),
    reply: ListReply,
}

#[derive(Default)]
pub(crate) struct ParamWaits {
    singles: Vec<ParamWait>,
    lists: BTreeMap<Sysid, ListFetch>,
}

pub(crate) fn request_read(sysid: Sysid, component: u8, name: &ParamName) -> MavMessage {
    MavMessage::PARAM_REQUEST_READ(PARAM_REQUEST_READ_DATA {
        param_index: -1,
        target_system: sysid.get(),
        target_component: component,
        param_id: name.as_str().into(),
    })
}

fn request_index(sysid: Sysid, component: u8, index: u16) -> MavMessage {
    MavMessage::PARAM_REQUEST_READ(PARAM_REQUEST_READ_DATA {
        param_index: i16::try_from(index).unwrap_or(i16::MAX),
        target_system: sysid.get(),
        target_component: component,
        param_id: "".into(),
    })
}

pub(crate) fn request_list(sysid: Sysid, component: u8) -> MavMessage {
    MavMessage::PARAM_REQUEST_LIST(PARAM_REQUEST_LIST_DATA {
        target_system: sysid.get(),
        target_component: component,
    })
}

/// Bit equality, because a PX4 integer's bytes may form a NaN, except that zero matches either
/// sign.
fn same_wire(echoed: f32, sent: f32) -> bool {
    echoed.to_bits() == sent.to_bits() || (echoed == 0.0 && sent == 0.0)
}

fn reading(value: &PARAM_VALUE_DATA, convention: ParamConvention) -> Option<ParamReading> {
    let name = ParamName::new(value.param_id.to_str().ok()?)?;
    let ty = ParamType::from_mav(value.param_type)?;
    Some(ParamReading {
        name,
        value: convention.decode(value.param_value, ty),
        ty,
        index: value.param_index,
        count: value.param_count,
    })
}

impl ParamWaits {
    #[expect(clippy::too_many_arguments, reason = "one wait, built in one place")]
    pub fn insert_single(
        &mut self,
        flight: Flight,
        link: LinkId,
        sysid: Sysid,
        name: ParamName,
        op: ParamOp,
        convention: ParamConvention,
        deadline: Instant,
        reply: ParamReply,
    ) {
        self.singles.push(ParamWait {
            _flight: flight,
            link,
            sysid,
            name,
            op,
            convention,
            deadline,
            other_echo: None,
            reply,
        });
    }

    pub fn insert_list(
        &mut self,
        flight: Flight,
        link: LinkId,
        sysid: Sysid,
        convention: ParamConvention,
        now: Instant,
        reply: ListReply,
    ) {
        self.lists.insert(
            sysid,
            ListFetch {
                _flight: flight,
                link,
                convention,
                count: None,
                values: BTreeMap::new(),
                deadline: now + LIST_TIMEOUT,
                retry_at: now + LIST_RETRY,
                attempts: 0,
                progress: (None, 0),
                reply,
            },
        );
    }

    /// A PARAM_VALUE from the vehicle's autopilot, received on `link`.
    pub fn on_value(&mut self, link: LinkId, sysid: Sysid, value: &PARAM_VALUE_DATA) {
        let name = value.param_id.to_str().ok().and_then(ParamName::new);
        let fetching = self.lists.contains_key(&sysid);
        let mut index = 0;
        while index < self.singles.len() {
            let wait = &mut self.singles[index];
            if wait.link != link || wait.sysid != sysid || Some(&wait.name) != name.as_ref() {
                index += 1;
                continue;
            }
            let result = match reading(value, wait.convention) {
                None => Err(ParamError::NoResponse),
                Some(read) => match wait.op {
                    ParamOp::Write { wire } if !same_wire(value.param_value, wire) => {
                        if fetching {
                            wait.other_echo = Some(read.value);
                            index += 1;
                            continue;
                        }
                        Err(ParamError::Rejected { echoed: read.value })
                    }
                    _ => Ok(read),
                },
            };
            let wait = self.singles.swap_remove(index);
            let _ = wait.reply.send(result);
        }
        if let Some(fetch) = self.lists.get_mut(&sysid)
            && fetch.link == link
            && value.param_count > 0
        {
            fetch.count = Some(value.param_count);
            if value.param_index < value.param_count
                && let Some(read) = reading(value, fetch.convention)
            {
                fetch.values.insert(value.param_index, read);
            }
            if fetch
                .count
                .is_some_and(|count| fetch.values.len() >= usize::from(count))
                && let Some(done) = self.lists.remove(&sysid)
            {
                let _ = done.reply.send(Ok(done.values.into_values().collect()));
            }
        }
    }

    /// Fails what is past its deadline, drops what nobody waits for any more, and returns the
    /// re-requests stalled fetches need, per vehicle with the link they go out on, addressed to
    /// `component`.
    pub fn tick(&mut self, now: Instant, component: u8) -> Vec<(Sysid, LinkId, Vec<MavMessage>)> {
        let mut index = 0;
        while index < self.singles.len() {
            if self.singles[index].deadline <= now {
                let wait = self.singles.swap_remove(index);
                let error = match wait.other_echo {
                    Some(echoed) => ParamError::Rejected { echoed },
                    None => ParamError::NoResponse,
                };
                let _ = wait.reply.send(Err(error));
            } else {
                index += 1;
            }
        }
        self.lists.retain(|_, fetch| !fetch.reply.is_closed());
        let mut resend = Vec::new();
        let mut failed = Vec::new();
        for (sysid, fetch) in &mut self.lists {
            if fetch.deadline <= now {
                failed.push(*sysid);
                continue;
            }
            if fetch.retry_at > now {
                continue;
            }
            fetch.retry_at = now + LIST_RETRY;
            let progress = (fetch.count, fetch.values.len());
            if progress != fetch.progress {
                fetch.progress = progress;
                fetch.attempts = 0;
            }
            fetch.attempts += 1;
            if fetch.attempts > LIST_MAX_RETRIES {
                failed.push(*sysid);
                continue;
            }
            let messages = match fetch.count {
                None => vec![request_list(*sysid, component)],
                Some(count) => (0..count)
                    .filter(|index| !fetch.values.contains_key(index))
                    .take(MISSING_BURST)
                    .map(|index| request_index(*sysid, component, index))
                    .collect(),
            };
            resend.push((*sysid, fetch.link, messages));
        }
        for sysid in failed {
            if let Some(fetch) = self.lists.remove(&sysid) {
                let error = match fetch.count {
                    None => ParamError::NoResponse,
                    Some(count) => ParamError::Incomplete {
                        received: u16::try_from(fetch.values.len()).unwrap_or(u16::MAX),
                        count,
                    },
                };
                let _ = fetch.reply.send(Err(error));
            }
        }
        resend
    }

    /// Fails every read, write and fetch of `sysid` pinned to a link `on` accepts with `error`.
    pub fn fail(&mut self, sysid: Sysid, on: impl Fn(LinkId) -> bool, error: &ParamError) {
        let (failed, kept): (Vec<ParamWait>, Vec<ParamWait>) = std::mem::take(&mut self.singles)
            .into_iter()
            .partition(|wait| wait.sysid == sysid && on(wait.link));
        self.singles = kept;
        for wait in failed {
            let _ = wait.reply.send(Err(error.clone()));
        }
        if self.lists.get(&sysid).is_some_and(|fetch| on(fetch.link))
            && let Some(fetch) = self.lists.remove(&sysid)
        {
            let _ = fetch.reply.send(Err(error.clone()));
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let singles = self.singles.iter().map(|wait| wait.deadline);
        let lists = self
            .lists
            .values()
            .map(|fetch| fetch.retry_at.min(fetch.deadline));
        singles.chain(lists).min()
    }
}
