//! Autopilot reboot (spec FLT-32). The reboot ends the vehicle's calibration session first, never
//! overrides the vehicle's own armed refusal, drops the fetched parameter list, and holds the
//! vehicle's setup turn until a list fetched after the reboot lands.
//!
//! A fast reboot can keep the link epoch, and PX4 keeps sending HEARTBEAT for a moment before it
//! restarts. So the refetch starts only on evidence of the restart: a boot time lower than one
//! seen before, or a new link epoch.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use ops_api::{GuardSite, LinkEpoch, SendError, Sysid};
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{Actor, EventKind};
use simi_mavlink::{CommandLong, Profile};
use tokio::sync::oneshot;
use tokio::time::Instant;
use utoipa::ToSchema;

use crate::calibration::{CalibrationError, Calibrations, Shared, result_name};
use crate::params::AUTO_RETRY_AFTER;
use crate::params::write::{Turn, WriteError, audit};

const REBOOT: EventKind = EventKind::setting("fleet.reboot");
/// The turn is held at most this long after the answer, for a vehicle that never comes back.
const GIVE_UP: Duration = Duration::from_secs(120);

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RebootBody {
    /// The operator states that the vehicle's links drop while it restarts.
    pub link_drop_acknowledged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RebootOutcome {
    Accepted,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RebootAccepted {
    pub outcome: RebootOutcome,
}

/// A reboot asked of the task that holds, or takes, the vehicle's setup turn.
pub(crate) struct RebootOrder {
    actor: Actor,
    reply: Reply,
}

type Reply = oneshot::Sender<Result<(), CalibrationError>>;

/// Reboots a disarmed vehicle's autopilot. A running calibration session ends first. Afterwards
/// the parameter list is gone until it is fetched again from the restarted vehicle.
#[utoipa::path(post, path = "/vehicles/{sysid}/reboot",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = RebootBody,
    responses((status = 200, body = RebootAccepted)))]
pub(crate) async fn reboot(
    actor: Actor,
    State(calibrations): State<Calibrations>,
    Path(sysid): Path<u8>,
    axum::Json(body): axum::Json<RebootBody>,
) -> Response {
    match ordered(&calibrations, sysid, body.link_drop_acknowledged, actor).await {
        Ok(()) => Json(RebootAccepted {
            outcome: RebootOutcome::Accepted,
        })
        .into_response(),
        Err(error) => error.into_response(),
    }
}

async fn ordered(
    calibrations: &Calibrations,
    sysid: u8,
    link_drop_acknowledged: bool,
    actor: Actor,
) -> Result<(), CalibrationError> {
    if !link_drop_acknowledged {
        return Err(CalibrationError::RebootNotConfirmed);
    }
    let shared = calibrations.shared();
    let sysid = Sysid::new(sysid).ok_or(CalibrationError::UnknownVehicle)?;
    shared
        .states()
        .snapshot(sysid)
        .ok_or(CalibrationError::UnknownVehicle)?;
    if let Some(reason) = shared.blocked(GuardSite::AutopilotReboot, sysid) {
        return Err(CalibrationError::Blocked(reason));
    }
    let (reply, answer) = oneshot::channel();
    calibrations.order_reboot(sysid, RebootOrder { actor, reply })?;
    answer.await.expect("a reboot answers")
}

/// A reboot of a vehicle with no session: it takes the turn itself.
pub(crate) async fn run_alone(shared: Arc<Shared>, sysid: Sysid, order: RebootOrder) {
    let writes = shared.writes();
    match writes.turn(sysid) {
        Ok(turn) => run_holding_turn(&shared, sysid, order, turn).await,
        Err(_) => {
            shared.end_reboot(sysid);
            let _ = order.reply.send(Err(CalibrationError::SetupBusy));
        }
    }
}

/// Sends the reboot under `turn`. A refused reboot releases the turn before it answers; an
/// accepted or unconfirmed one keeps it until the list is fetched again or the give-up.
pub(crate) async fn run_holding_turn(
    shared: &Shared,
    sysid: Sysid,
    order: RebootOrder,
    turn: Turn<'_>,
) {
    let RebootOrder { actor, reply } = order;
    let refuse = |turn: Turn<'_>, reply: Reply, error: CalibrationError| {
        drop(turn);
        shared.end_reboot(sysid);
        let _ = reply.send(Err(error));
    };
    if let Err(reason) = shared.params().current(sysid)
        && WriteError::from(reason) == WriteError::ListBusy
    {
        return refuse(turn, reply, CalibrationError::ListBusy);
    }
    let Some(vehicle) = shared.states().snapshot(sysid) else {
        return refuse(turn, reply, CalibrationError::UnknownVehicle);
    };
    let firmware = match vehicle.profile {
        Profile::Resolved { firmware } => Some(firmware),
        Profile::Unresolved | Profile::Unsupported { .. } => None,
    };
    let epoch = vehicle.link_epoch;
    let boots_before = boots(shared, sysid);
    if let Some(reason) = shared.blocked(GuardSite::AutopilotReboot, sysid) {
        return refuse(turn, reply, CalibrationError::Blocked(reason));
    }
    let answer = shared.queue(sysid, CommandLong::reboot_autopilot()).await;
    let answered = Instant::now();
    let result = match answer {
        Ok(()) => Ok(()),
        Err(SendError::NoAck | SendError::AckAmbiguous | SendError::Superseded) => {
            Err(CalibrationError::RebootUnconfirmed)
        }
        Err(SendError::VehicleRejected(result)) => Err(CalibrationError::RebootRejected(result)),
        Err(SendError::LinkUnavailable(unavailable)) => {
            return refuse(turn, reply, CalibrationError::Link(unavailable));
        }
        Err(SendError::RequestInFlight { .. }) => {
            return refuse(turn, reply, CalibrationError::RebootInProgress);
        }
    };
    let audited = json!({
        "sysid": sysid.get(),
        "firmware": firmware.map(|firmware| format!("{firmware:?}").to_ascii_lowercase()),
        "link_drop_acknowledged": true,
        "outcome": match &result {
            Ok(()) => "accepted",
            Err(CalibrationError::RebootUnconfirmed) => "unconfirmed",
            Err(_) => "rejected",
        },
        "result": match &result {
            Err(CalibrationError::RebootRejected(result)) => Some(result_name(*result)),
            _ => None,
        },
    });
    let target = format!("/vehicles/{}/reboot", sysid.get());
    if let Err(CalibrationError::RebootRejected(_)) = result {
        drop(turn);
        shared.end_reboot(sysid);
        audit(&shared.writes().store, actor, REBOOT, target, audited).await;
        let _ = reply.send(result);
        return;
    }
    let hold = std::time::Instant::now() + GIVE_UP;
    shared.params().forget(sysid, epoch, hold);
    audit(&shared.writes().store, actor, REBOOT, target, audited).await;
    let _ = reply.send(result);
    refetch(shared, sysid, epoch, boots_before, answered + GIVE_UP).await;
    drop(turn);
    shared.end_reboot(sysid);
}

fn boots(shared: &Shared, sysid: Sysid) -> u64 {
    shared.boots.borrow().get(&sysid).copied().unwrap_or(0)
}

/// Waits for evidence that the vehicle restarted, then fetches its list every
/// [`AUTO_RETRY_AFTER`] until one lands, or until `give_up`.
async fn refetch(
    shared: &Shared,
    sysid: Sysid,
    epoch: LinkEpoch,
    boots_before: u64,
    give_up: Instant,
) {
    let params = shared.params();
    let mut boot_counts = shared.boots.subscribe();
    let mut fleet = shared.states().subscribe();
    let mut book = params.subscribe();
    let mut rebooted = false;
    let mut next_fetch: Option<Instant> = None;
    loop {
        rebooted = rebooted
            || boots(shared, sysid) > boots_before
            || shared
                .states()
                .snapshot(sysid)
                .is_some_and(|vehicle| vehicle.link_epoch != epoch);
        if rebooted {
            if params.current(sysid).is_ok() {
                return;
            }
            let now = Instant::now();
            if next_fetch.is_none_or(|at| at <= now) {
                let _ = params.fetch(sysid);
                next_fetch = Some(now + AUTO_RETRY_AFTER);
            }
        }
        let retry = next_fetch.unwrap_or(give_up);
        tokio::select! {
            _ = boot_counts.changed() => {}
            _ = fleet.changed() => {}
            _ = book.changed() => {}
            () = tokio::time::sleep_until(retry), if rebooted => {}
            () = tokio::time::sleep_until(give_up) => return,
        }
    }
}
