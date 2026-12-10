//! Gimbal and tracking commands (spec A-13, A-14, OPS-10).
//!
//! Operator gimbal commands carry angles only; the rate fields stay NaN, because a rate keeps the
//! gimbal turning after the link drops. Pointing at a location, clearing it and stopping tracking
//! go only to the tracking component the vehicle reported: an ROI sent to the autopilot turns the
//! whole vehicle. An operator gimbal command while this server's map pointing is active takes the
//! gimbal back: the pointing shows `Overridden` and a stop goes to the tracking component first,
//! without waiting for its answer.
//!
//! The take-back runs in the gimbal request's turn, so a pointing the operator sends after it
//! reaches the fleet after the override.

use std::num::NonZeroU8;
use std::sync::Arc;
use std::time::Duration;

use ops_api::{
    EarlierCopies, GimbalPointing, LinkControl, QueuedBy, TargetComponent, VehicleSnapshot,
};
use simi_mavlink::CommandLong;

use crate::actor::Input;
use crate::command::issue::IssueError;
use crate::fleet::Fleet;

/// How long a take-back waits for room in the fleet's input queue. The queue is full only when its
/// router stalled; a longer wait would hold the vehicle's turn.
pub(crate) const TAKE_BACK_INPUT_WAIT: Duration = Duration::from_millis(20);

/// Where camera commands go, and gimbal angles when the vehicle announced no gimbal manager, as
/// in the old GCS.
pub(crate) const DEFAULT_PAYLOAD_COMPONENT: NonZeroU8 = NonZeroU8::new(100).unwrap();

/// The gimbal manager the companion announced on this sysid, or the default component.
pub(crate) fn angles_target(vehicle: &VehicleSnapshot) -> TargetComponent {
    let announced = vehicle
        .target_intel
        .and_then(|intel| intel.gimbal_manager)
        .filter(|address| address.sysid == vehicle.sysid)
        .map(|address| address.component);
    TargetComponent::Id(announced.unwrap_or(DEFAULT_PAYLOAD_COMPONENT))
}

/// Spec A-13. Before an operator gimbal command: if this server's pointing is active, mark it
/// overridden and queue a stop to the tracking component. The stop's answer is not awaited and its
/// failure never holds the operator back. When the fleet cannot take the mark within
/// [`TAKE_BACK_INPUT_WAIT`], nothing is queued and the gimbal request is [`IssueError::Busy`]: a
/// cancelled send was never delivered, so the mark and the stop happen together or not at all.
pub(crate) async fn take_back(
    link: &Arc<dyn LinkControl>,
    fleet: &Fleet,
    vehicle: &VehicleSnapshot,
) -> Result<(), IssueError> {
    if !matches!(vehicle.pointing, GimbalPointing::Active { .. }) {
        return Ok(());
    }
    let overridden = Input::Pointing(GimbalPointing::Overridden);
    tokio::time::timeout(TAKE_BACK_INPUT_WAIT, fleet.input(vehicle.sysid, overridden))
        .await
        .map_err(|_| IssueError::Busy)?;
    let Some(tracking) = tracking_component(vehicle) else {
        return Ok(());
    };
    let sysid = vehicle.sysid;
    let stop = CommandLong::stop_tracking().into();
    let answer = link
        .queue_command(
            sysid,
            TargetComponent::Id(tracking),
            stop,
            QueuedBy::Operator,
            EarlierCopies::Keep,
        )
        .await;
    tokio::spawn(async move {
        if let Err(error) = answer.await {
            tracing::warn!(
                sysid = sysid.get(),
                ?error,
                "operator_override stop_tracking failed"
            );
        }
    });
    Ok(())
}

/// Spec A-13. The tracking component the companion reported, if it belongs to this sysid.
pub(crate) fn tracking_component(vehicle: &VehicleSnapshot) -> Option<NonZeroU8> {
    vehicle
        .target_intel
        .and_then(|intel| intel.tracking_component)
        .filter(|address| address.sysid == vehicle.sysid)
        .map(|address| address.component)
}
