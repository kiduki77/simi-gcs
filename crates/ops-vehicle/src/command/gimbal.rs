//! Gimbal and tracking commands (spec A-13, A-14, OPS-10).
//!
//! Operator gimbal commands carry angles only; the rate fields stay NaN, because a rate keeps the
//! gimbal turning after the link drops. Pointing at a location, clearing it and stopping tracking
//! go only to the tracking component the vehicle reported: an ROI sent to the autopilot turns the
//! whole vehicle. An operator gimbal command while this server's map pointing is active takes the
//! gimbal back: the pointing shows `Overridden` and a stop goes to the tracking component first,
//! without waiting for its answer.

use std::future::{Future, poll_fn};
use std::num::NonZeroU8;
use std::sync::Arc;
use std::task::Poll;

use ops_api::{GimbalPointing, LinkControl, TargetComponent, VehicleSnapshot};
use simi_mavlink::CommandLong;

use crate::actor::Input;
use crate::fleet::Fleet;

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
/// failure never holds the operator back.
pub(crate) async fn take_back(
    link: &Arc<dyn LinkControl>,
    fleet: &Fleet,
    vehicle: &VehicleSnapshot,
) {
    if !matches!(vehicle.pointing, GimbalPointing::Active { .. }) {
        return;
    }
    fleet
        .input(vehicle.sysid, Input::Pointing(GimbalPointing::Overridden))
        .await;
    let Some(tracking) = tracking_component(vehicle) else {
        return;
    };
    let sysid = vehicle.sysid;
    let link = Arc::clone(link);
    let mut stop = Box::pin(async move {
        let sent = link
            .send_command(
                sysid,
                TargetComponent::Id(tracking),
                CommandLong::stop_tracking().into(),
            )
            .await;
        if let Err(error) = sent {
            tracing::warn!(
                sysid = sysid.get(),
                ?error,
                "operator_override stop_tracking failed"
            );
        }
    });
    // One poll hands the stop to the link manager's queue before the operator's command.
    let finished = poll_fn(|cx| Poll::Ready(stop.as_mut().poll(cx).is_ready())).await;
    if !finished {
        tokio::spawn(stop);
    }
}

/// Spec A-13. The tracking component the companion reported, if it belongs to this sysid.
pub(crate) fn tracking_component(vehicle: &VehicleSnapshot) -> Option<NonZeroU8> {
    vehicle
        .target_intel
        .and_then(|intel| intel.tracking_component)
        .filter(|address| address.sysid == vehicle.sysid)
        .map(|address| address.component)
}
