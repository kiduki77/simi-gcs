//! Mission, fence and rally transfers with one vehicle over the MAVLink mission protocol: upload,
//! download and clear.
//!
//! Each transfer holds the vehicle's mission slot (spec A-17) and runs on the link it began on.
//! A transfer is a small state machine fed with the replies addressed to the GCS on that link; the
//! driver resends after [`MISSION_RETRY`] of silence, fails after [`MISSION_RETRIES`] resends
//! without progress or [`MISSION_TIMEOUT`] without progress, and fails at once when the identity
//! gate stops the link from carrying it (spec A-15). An upload succeeds only on an ACCEPTED ACK
//! after the vehicle asked for every item. Encoding happens before anything is sent, so a
//! mission the codec refuses never reaches the vehicle (spec A-24).

use std::time::Duration;

use ops_api::link::BoxFuture;
use ops_api::{
    Downloaded, LinkUnavailable, MavlinkFrame, MissionError, MissionTransfer, Onboard, SendError,
    Sysid,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MISSION_ACK_DATA, MISSION_CLEAR_ALL_DATA, MISSION_COUNT_DATA, MISSION_ITEM_INT_DATA,
    MISSION_REQUEST_INT_DATA, MISSION_REQUEST_LIST_DATA, MavMessage, MavMissionResult,
};
use simi_mavlink::{
    FencePolygon, GCS_COMPONENT_ID, GCS_SYSTEM_ID, MissionCodec, MissionKind, RallyItem, WireItem,
    fence_codec, rally_codec,
};
use tokio::sync::broadcast;
use tokio::time::{Instant, sleep_until};

use crate::manager::{LinkManager, MissionTransaction};

/// Silence after which the last message is sent again (MAVLink mission protocol, about 1 s).
pub const MISSION_RETRY: Duration = Duration::from_secs(1);
/// Resends in a row without progress before the transfer fails.
pub const MISSION_RETRIES: u32 = 5;
/// The longest a transfer waits for progress, even while the vehicle keeps talking (spec A-17).
pub const MISSION_TIMEOUT: Duration = Duration::from_secs(15);

impl LinkManager {
    /// Replaces the vehicle's mission with `items`, encoded for its firmware.
    pub async fn upload_mission(
        &self,
        sysid: Sysid,
        items: &[WireItem],
    ) -> Result<(), MissionError> {
        let (tx, frames) = self.begin(sysid).await?;
        let codec =
            MissionCodec::for_vehicle(tx.profile, tx.version).map_err(MissionError::Codec)?;
        let wire = codec.encode(items).map_err(MissionError::Codec)?;
        drive(tx, frames, Upload::new(MissionKind::Mission, wire)).await
    }

    /// Replaces the vehicle's fence with `polygons`. The firmware gate for missions applies.
    pub async fn upload_fence(
        &self,
        sysid: Sysid,
        polygons: &[FencePolygon],
    ) -> Result<(), MissionError> {
        let (tx, frames) = self.begin(sysid).await?;
        MissionCodec::for_vehicle(tx.profile, tx.version).map_err(MissionError::Codec)?;
        let wire = fence_codec::encode(polygons).map_err(MissionError::Codec)?;
        drive(tx, frames, Upload::new(MissionKind::Fence, wire)).await
    }

    pub async fn download_mission(
        &self,
        sysid: Sysid,
    ) -> Result<Downloaded<Vec<WireItem>>, MissionError> {
        let (tx, frames) = self.begin(sysid).await?;
        let codec = MissionCodec::for_vehicle(tx.profile, tx.version);
        let wire = drive(tx, frames, Download::new(MissionKind::Mission)).await?;
        let decoded = codec.and_then(|codec| codec.decode(&wire));
        Ok(Downloaded { wire, decoded })
    }

    pub async fn download_fence(
        &self,
        sysid: Sysid,
    ) -> Result<Downloaded<Vec<FencePolygon>>, MissionError> {
        let (tx, frames) = self.begin(sysid).await?;
        let codec = MissionCodec::for_vehicle(tx.profile, tx.version);
        let wire = drive(tx, frames, Download::new(MissionKind::Fence)).await?;
        let decoded = codec.and_then(|_| fence_codec::decode(&wire));
        Ok(Downloaded { wire, decoded })
    }

    /// Replaces the vehicle's rally points with `points`. The firmware gate for missions applies.
    /// The upload sets the vehicle's rally total, so an empty list clears it.
    pub async fn upload_rally(
        &self,
        sysid: Sysid,
        points: &[RallyItem],
    ) -> Result<(), MissionError> {
        let (tx, frames) = self.begin(sysid).await?;
        MissionCodec::for_vehicle(tx.profile, tx.version).map_err(MissionError::Codec)?;
        let wire = rally_codec::encode(points).map_err(MissionError::Codec)?;
        drive(tx, frames, Upload::new(MissionKind::Rally, wire)).await
    }

    pub async fn download_rally(
        &self,
        sysid: Sysid,
    ) -> Result<Downloaded<Vec<RallyItem>>, MissionError> {
        let (tx, frames) = self.begin(sysid).await?;
        let codec = MissionCodec::for_vehicle(tx.profile, tx.version);
        let wire = drive(tx, frames, Download::new(MissionKind::Rally)).await?;
        let decoded = codec.and_then(|_| rally_codec::decode(&wire));
        Ok(Downloaded { wire, decoded })
    }

    /// Clears the vehicle's mission or fence. The firmware gate for missions applies.
    pub async fn clear_mission(&self, sysid: Sysid, kind: MissionKind) -> Result<(), MissionError> {
        let (tx, frames) = self.begin(sysid).await?;
        MissionCodec::for_vehicle(tx.profile, tx.version).map_err(MissionError::Codec)?;
        drive(tx, frames, Clear { kind }).await
    }

    /// One MISSION_SET_CURRENT for item `seq`, on the link the mission slot pins and to the
    /// route's autopilot. The message has no ACK, so it is sent once and MISSION_CURRENT tells
    /// whether the vehicle took it.
    #[expect(
        deprecated,
        reason = "PX4 v1.18 refuses command 224 and moves the current item only by this message"
    )]
    pub async fn set_mission_current(&self, sysid: Sysid, seq: u16) -> Result<(), MissionError> {
        use simi_mavlink::mavlink::dialects::ardupilotmega::MISSION_SET_CURRENT_DATA;

        let tx = self.begin_mission(sysid).await.map_err(slot_refused)?;
        let message = MavMessage::MISSION_SET_CURRENT(MISSION_SET_CURRENT_DATA {
            seq,
            target_system: sysid.get(),
            target_component: tx.component,
        });
        tx.send(message)
            .await
            .map_err(|error| lost(error, Onboard::Untouched))
    }

    /// Claims the mission slot, subscribed to frames first so no reply is missed.
    async fn begin(
        &self,
        sysid: Sysid,
    ) -> Result<(MissionTransaction, broadcast::Receiver<MavlinkFrame>), MissionError> {
        let frames = self.subscribe_frames();
        let tx = self.begin_mission(sysid).await.map_err(slot_refused)?;
        Ok((tx, frames))
    }
}

fn slot_refused(error: SendError) -> MissionError {
    match error {
        SendError::RequestInFlight { .. } => MissionError::Busy,
        error => lost(error, Onboard::Untouched),
    }
}

impl MissionTransfer for LinkManager {
    fn upload_fence(
        &self,
        sysid: Sysid,
        polygons: Vec<FencePolygon>,
    ) -> BoxFuture<'_, Result<(), MissionError>> {
        Box::pin(async move { LinkManager::upload_fence(self, sysid, &polygons).await })
    }

    fn download_fence(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Downloaded<Vec<FencePolygon>>, MissionError>> {
        Box::pin(LinkManager::download_fence(self, sysid))
    }

    fn clear_fence(&self, sysid: Sysid) -> BoxFuture<'_, Result<(), MissionError>> {
        Box::pin(self.clear_mission(sysid, MissionKind::Fence))
    }

    fn set_mission_current(
        &self,
        sysid: Sysid,
        seq: u16,
    ) -> BoxFuture<'_, Result<(), MissionError>> {
        Box::pin(LinkManager::set_mission_current(self, sysid, seq))
    }
}

const STOPPED: SendError = SendError::LinkUnavailable(LinkUnavailable::NoRoute);

fn unavailable(error: SendError) -> LinkUnavailable {
    match error {
        SendError::LinkUnavailable(reason) => reason,
        _ => LinkUnavailable::NoRoute,
    }
}

fn lost(error: SendError, onboard: Onboard) -> MissionError {
    MissionError::LinkUnavailable {
        reason: unavailable(error),
        onboard,
    }
}

/// Who the transfer talks to and which item list.
#[derive(Debug, Clone, Copy)]
struct Peer {
    system: u8,
    component: u8,
    kind: MissionKind,
}

impl Peer {
    fn count(self, count: u16) -> MavMessage {
        MavMessage::MISSION_COUNT(MISSION_COUNT_DATA {
            count,
            target_system: self.system,
            target_component: self.component,
            mission_type: self.kind.wire(),
            opaque_id: 0,
        })
    }

    fn item(self, seq: u16, item: &WireItem) -> MavMessage {
        MavMessage::MISSION_ITEM_INT(item.to_wire(seq, self.system, self.component, self.kind))
    }

    fn request_list(self) -> MavMessage {
        MavMessage::MISSION_REQUEST_LIST(MISSION_REQUEST_LIST_DATA {
            target_system: self.system,
            target_component: self.component,
            mission_type: self.kind.wire(),
        })
    }

    fn request(self, seq: u16) -> MavMessage {
        MavMessage::MISSION_REQUEST_INT(MISSION_REQUEST_INT_DATA {
            seq,
            target_system: self.system,
            target_component: self.component,
            mission_type: self.kind.wire(),
        })
    }

    fn clear_all(self) -> MavMessage {
        MavMessage::MISSION_CLEAR_ALL(MISSION_CLEAR_ALL_DATA {
            target_system: self.system,
            target_component: self.component,
            mission_type: self.kind.wire(),
        })
    }

    fn ack(self, result: MavMissionResult) -> MavMessage {
        MavMessage::MISSION_ACK(MISSION_ACK_DATA {
            target_system: self.system,
            target_component: self.component,
            mavtype: result,
            mission_type: self.kind.wire(),
            opaque_id: 0,
        })
    }
}

/// How the vehicle ended a transfer it did not complete.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Refusal {
    Rejected(MavMissionResult),
    IncompleteAck,
}

#[derive(Debug, PartialEq)]
enum Step<T> {
    /// Nothing new.
    Ignore,
    /// The transfer moved forward.
    Progress(MavMessage),
    /// The vehicle asked again for something it already had.
    Repeat(MavMessage),
    Done {
        send: Option<MavMessage>,
        result: Result<T, Refusal>,
    },
}

/// One kind of transfer as a state machine over the replies addressed to it.
trait Transfer {
    type Output;
    /// Whether its first message may change what the vehicle holds.
    const MUTATES: bool;
    fn kind(&self) -> MissionKind;
    /// The first message, and what goes again after silence.
    fn resend(&self, to: Peer) -> MavMessage;
    fn on_reply(&mut self, reply: &MavMessage, to: Peer) -> Step<Self::Output>;
}

struct Upload {
    kind: MissionKind,
    items: Vec<WireItem>,
    served: Vec<bool>,
    last_sent: Option<u16>,
}

impl Upload {
    fn new(kind: MissionKind, items: Vec<WireItem>) -> Self {
        Self {
            kind,
            served: vec![false; items.len()],
            items,
            last_sent: None,
        }
    }

    fn count(&self) -> u16 {
        u16::try_from(self.items.len()).expect("codecs refuse more items than a count carries")
    }
}

impl Transfer for Upload {
    type Output = ();
    const MUTATES: bool = true;

    fn kind(&self) -> MissionKind {
        self.kind
    }

    fn resend(&self, to: Peer) -> MavMessage {
        match self.last_sent {
            Some(seq) => to.item(seq, &self.items[usize::from(seq)]),
            None => to.count(self.count()),
        }
    }

    #[expect(deprecated, reason = "some firmware still asks with MISSION_REQUEST")]
    fn on_reply(&mut self, reply: &MavMessage, to: Peer) -> Step<()> {
        let seq = match reply {
            MavMessage::MISSION_REQUEST_INT(request) => request.seq,
            MavMessage::MISSION_REQUEST(request) => request.seq,
            MavMessage::MISSION_ACK(ack) => {
                let result = match ack.mavtype {
                    MavMissionResult::MAV_MISSION_ACCEPTED if self.served.contains(&false) => {
                        Err(Refusal::IncompleteAck)
                    }
                    MavMissionResult::MAV_MISSION_ACCEPTED => Ok(()),
                    refused => Err(Refusal::Rejected(refused)),
                };
                return Step::Done { send: None, result };
            }
            _ => return Step::Ignore,
        };
        let Some(served) = self.served.get_mut(usize::from(seq)) else {
            return Step::Ignore;
        };
        let first = !*served;
        *served = true;
        self.last_sent = Some(seq);
        let item = to.item(seq, &self.items[usize::from(seq)]);
        if first {
            Step::Progress(item)
        } else {
            Step::Repeat(item)
        }
    }
}

struct Download {
    kind: MissionKind,
    /// Empty until MISSION_COUNT arrives.
    items: Option<Vec<Option<MISSION_ITEM_INT_DATA>>>,
}

impl Download {
    fn new(kind: MissionKind) -> Self {
        Self { kind, items: None }
    }

    fn next_missing(items: &[Option<MISSION_ITEM_INT_DATA>]) -> Option<u16> {
        items
            .iter()
            .position(Option::is_none)
            .and_then(|seq| u16::try_from(seq).ok())
    }

    fn done(to: Peer, items: Vec<MISSION_ITEM_INT_DATA>) -> Step<Vec<MISSION_ITEM_INT_DATA>> {
        Step::Done {
            send: Some(to.ack(MavMissionResult::MAV_MISSION_ACCEPTED)),
            result: Ok(items),
        }
    }
}

impl Transfer for Download {
    type Output = Vec<MISSION_ITEM_INT_DATA>;
    const MUTATES: bool = false;

    fn kind(&self) -> MissionKind {
        self.kind
    }

    fn resend(&self, to: Peer) -> MavMessage {
        match self.items.as_deref().and_then(Self::next_missing) {
            Some(seq) => to.request(seq),
            None => to.request_list(),
        }
    }

    fn on_reply(&mut self, reply: &MavMessage, to: Peer) -> Step<Self::Output> {
        match (reply, &mut self.items) {
            (MavMessage::MISSION_COUNT(count), None) => {
                if count.count == 0 {
                    return Self::done(to, Vec::new());
                }
                self.items = Some(vec![None; usize::from(count.count)]);
                Step::Progress(to.request(0))
            }
            (MavMessage::MISSION_ITEM_INT(item), Some(items)) => {
                let Some(slot @ None) = items.get_mut(usize::from(item.seq)) else {
                    return Step::Ignore;
                };
                *slot = Some(item.clone());
                match Self::next_missing(items) {
                    Some(seq) => Step::Progress(to.request(seq)),
                    None => Self::done(to, items.iter().flatten().cloned().collect()),
                }
            }
            (MavMessage::MISSION_ACK(ack), _)
                if ack.mavtype != MavMissionResult::MAV_MISSION_ACCEPTED =>
            {
                Step::Done {
                    send: None,
                    result: Err(Refusal::Rejected(ack.mavtype)),
                }
            }
            _ => Step::Ignore,
        }
    }
}

struct Clear {
    kind: MissionKind,
}

impl Transfer for Clear {
    type Output = ();
    const MUTATES: bool = true;

    fn kind(&self) -> MissionKind {
        self.kind
    }

    fn resend(&self, to: Peer) -> MavMessage {
        to.clear_all()
    }

    fn on_reply(&mut self, reply: &MavMessage, _: Peer) -> Step<()> {
        let MavMessage::MISSION_ACK(ack) = reply else {
            return Step::Ignore;
        };
        let result = match ack.mavtype {
            MavMissionResult::MAV_MISSION_ACCEPTED => Ok(()),
            refused => Err(Refusal::Rejected(refused)),
        };
        Step::Done { send: None, result }
    }
}

/// The reply in `frame` when the transfer's vehicle sent it to the GCS on the pinned link about
/// the transfer's item list.
#[expect(deprecated, reason = "some firmware still asks with MISSION_REQUEST")]
fn addressed<'a>(
    frame: &'a MavlinkFrame,
    tx: &MissionTransaction,
    to: Peer,
) -> Option<&'a MavMessage> {
    // Components 0 and 1 answer for the autopilot, as they do for commands and parameters.
    let component = frame.header.component_id;
    let from_autopilot = matches!(component, 0 | 1) || component == to.component;
    if frame.link != tx.link() || frame.header.system_id != u32::from(to.system) || !from_autopilot
    {
        return None;
    }
    let (target, mission_type) = match &frame.message {
        MavMessage::MISSION_REQUEST_INT(m) => {
            ((m.target_system, m.target_component), m.mission_type)
        }
        MavMessage::MISSION_REQUEST(m) => ((m.target_system, m.target_component), m.mission_type),
        MavMessage::MISSION_COUNT(m) => ((m.target_system, m.target_component), m.mission_type),
        MavMessage::MISSION_ITEM_INT(m) => ((m.target_system, m.target_component), m.mission_type),
        MavMessage::MISSION_ACK(m) => ((m.target_system, m.target_component), m.mission_type),
        _ => return None,
    };
    (target == (GCS_SYSTEM_ID, GCS_COMPONENT_ID) && mission_type == to.kind.wire())
        .then_some(&frame.message)
}

/// Runs `transfer` to its end on the transaction's link.
async fn drive<T: Transfer>(
    mut tx: MissionTransaction,
    mut frames: broadcast::Receiver<MavlinkFrame>,
    mut transfer: T,
) -> Result<T::Output, MissionError> {
    let to = Peer {
        system: tx.sysid().get(),
        component: tx.component,
        kind: transfer.kind(),
    };
    let mut onboard = Onboard::Untouched;
    if let Err(error) = send(&tx, transfer.resend(to), T::MUTATES, &mut onboard).await {
        return Err(lost(error, onboard));
    }
    let mut retries = 0;
    let mut retry_at = Instant::now() + MISSION_RETRY;
    let mut give_up_at = Instant::now() + MISSION_TIMEOUT;
    loop {
        let reply = tokio::select! {
            biased;
            _ = tx.ended.changed() => {
                return Err(lost(tx.ended().unwrap_or(STOPPED), onboard));
            }
            () = sleep_until(retry_at.min(give_up_at)) => None,
            frame = frames.recv() => match frame {
                Ok(frame) => match addressed(&frame, &tx, to) {
                    Some(message) => Some(message.clone()),
                    None => continue,
                },
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return Err(lost(STOPPED, onboard)),
            },
        };
        let now = Instant::now();
        let step = match reply {
            Some(message) => transfer.on_reply(&message, to),
            None if now >= give_up_at || retries >= MISSION_RETRIES => {
                if T::MUTATES && onboard == Onboard::Unknown {
                    let cancel = to.ack(MavMissionResult::MAV_MISSION_OPERATION_CANCELLED);
                    let _ = tx.send(cancel).await;
                }
                return Err(MissionError::NoResponse { onboard });
            }
            None => {
                retries += 1;
                retry_at = now + MISSION_RETRY;
                Step::Repeat(transfer.resend(to))
            }
        };
        let message = match step {
            Step::Ignore => continue,
            Step::Progress(message) => {
                retries = 0;
                retry_at = now + MISSION_RETRY;
                give_up_at = now + MISSION_TIMEOUT;
                message
            }
            Step::Repeat(message) => {
                retry_at = retry_at.max(now + MISSION_RETRY);
                message
            }
            Step::Done { send: last, result } => {
                if let Some(last) = last {
                    let _ = tx.send(last).await;
                }
                return result.map_err(|refusal| match refusal {
                    Refusal::Rejected(result) => MissionError::Rejected { result, onboard },
                    Refusal::IncompleteAck => MissionError::IncompleteAck { onboard },
                });
            }
        };
        if let Err(error) = send(&tx, message, T::MUTATES, &mut onboard).await {
            return Err(lost(error, onboard));
        }
    }
}

/// Queues one message. A full queue drops it like a lost packet, and the resend covers it.
async fn send(
    tx: &MissionTransaction,
    message: MavMessage,
    mutates: bool,
    onboard: &mut Onboard,
) -> Result<(), SendError> {
    match tx.send(message).await {
        Ok(()) => {
            if mutates {
                *onboard = Onboard::Unknown;
            }
            Ok(())
        }
        Err(SendError::LinkUnavailable(LinkUnavailable::Congested)) => Ok(()),
        Err(error) => Err(error),
    }
}
