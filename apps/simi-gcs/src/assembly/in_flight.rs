//! The in-flight analyser (G4-35) as the GCS wires it. Frames come from the link manager's raw
//! feed, decoded here under each sysid's identity state, and the requests go to G4-34 intake
//! through the field analyser's sink. Nothing here reaches a vehicle.

use std::ops::RangeInclusive;
use std::sync::Arc;

use ops_api::{AnchorFeed, IdentityState, MavlinkFrame, MissionState, Sysid, SystemClock};
use ops_link::manager::{LinkManager, VehicleLinks};
use ops_mission::plan::{AltitudeFrame, PhotoTrigger, PlanPoint};
use ops_mission::survey::world_capture::CaptureTrigger;
use ops_mission::upload::UploadedItem;
use ops_records::field_analysis::{FieldAnalysisSettings, FieldGround, ReshootSink};
use ops_records::in_flight::{
    FlightCapture, FlownItem, InFlightAnalyses, InFlightParts, InFlightPlan, InFlightPlans,
    LiveFrame, LiveInput, LiveMessage, LiveTrigger,
};
use simi_http::BoxFuture;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavMessage, MavModeFlag, MissionState as WireMissionState,
};
use simi_store::Store;
use tokio::sync::{broadcast, watch};

use super::field_analysis::{Flown, FlownCapture, UploadPlans};

const NAV_WAYPOINT: u32 = 16;
const DO_CHANGE_SPEED: u32 = 178;
const DO_MOUNT_CONTROL: u32 = 205;
const DO_SET_CAM_TRIGG_DIST: u32 = 206;
/// How far a wire waypoint may lie from the plan point it was made from, in 1e-7 degrees (about
/// 2 m).
const SAME_POINT_E7: i64 = 200;

/// What the analyser is built from.
pub(super) struct InFlightWiring {
    pub store: Store,
    pub plans: Arc<UploadPlans>,
    pub ground: Arc<dyn FieldGround>,
    pub sink: Arc<dyn ReshootSink>,
    pub gcs_id: String,
    pub settings: Arc<dyn Fn() -> FieldAnalysisSettings + Send + Sync>,
}

/// Starts the analyser and the task that feeds it the link manager's frames and clock anchors.
pub(super) fn start(wiring: InFlightWiring, manager: &LinkManager) -> InFlightAnalyses {
    let cores = std::thread::available_parallelism()
        .map_or(1, |cores| u32::try_from(cores.get()).unwrap_or(u32::MAX));
    let analyses = InFlightAnalyses::start(InFlightParts {
        store: wiring.store,
        plans: wiring.plans,
        ground: wiring.ground,
        sink: wiring.sink,
        gcs_id: wiring.gcs_id,
        settings: wiring.settings,
        clock: Arc::new(SystemClock),
        cores,
        on_run: None,
    });
    tokio::spawn(pump(
        manager.subscribe_frames(),
        manager.clock_anchors(),
        manager.vehicle_links(),
        analyses.clone(),
    ));
    analyses
}

/// Feeds every frame the analyser reads, in order, until the manager goes.
async fn pump(
    mut frames: broadcast::Receiver<MavlinkFrame>,
    mut anchors: broadcast::Receiver<AnchorFeed>,
    links: watch::Receiver<VehicleLinks>,
    analyses: InFlightAnalyses,
) {
    let mut anchors_open = true;
    loop {
        let input = tokio::select! {
            frame = frames.recv() => match frame {
                Ok(frame) => {
                    let identity = u8::try_from(frame.header.system_id)
                        .ok()
                        .and_then(Sysid::new)
                        .and_then(|sysid| links.borrow().get(&sysid).map(|v| v.identity.clone()));
                    let Some(identity) = identity else {
                        continue;
                    };
                    match live_frame(&frame, &identity) {
                        Some(live) => LiveInput::Frame(Box::new(live)),
                        None => continue,
                    }
                }
                Err(broadcast::error::RecvError::Lagged(frames)) => LiveInput::Lagged(frames),
                Err(broadcast::error::RecvError::Closed) => return,
            },
            anchor = anchors.recv(), if anchors_open => match anchor {
                Ok(anchor) => LiveInput::Anchor(anchor),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    anchors_open = false;
                    continue;
                }
            },
        };
        analyses.feed(input).await;
    }
}

fn mission_state(state: WireMissionState) -> MissionState {
    match state {
        WireMissionState::MISSION_STATE_UNKNOWN => MissionState::Unknown,
        WireMissionState::MISSION_STATE_NO_MISSION => MissionState::NoMission,
        WireMissionState::MISSION_STATE_NOT_STARTED => MissionState::NotStarted,
        WireMissionState::MISSION_STATE_ACTIVE => MissionState::Active,
        WireMissionState::MISSION_STATE_PAUSED => MissionState::Paused,
        WireMissionState::MISSION_STATE_COMPLETE => MissionState::Complete,
    }
}

/// What the analyser reads of `frame`, under the identity state of its sysid when it arrived.
/// `None` for a message the analyser does not read.
pub(crate) fn live_frame(frame: &MavlinkFrame, identity: &IdentityState) -> Option<LiveFrame> {
    let sysid = Sysid::new(u8::try_from(frame.header.system_id).ok()?)?;
    let message = match &frame.message {
        MavMessage::HEARTBEAT(heartbeat) => LiveMessage::Heartbeat {
            armed: heartbeat
                .base_mode
                .contains(MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED),
        },
        MavMessage::GLOBAL_POSITION_INT(position) => LiveMessage::GlobalPosition {
            time_boot_ms: position.time_boot_ms,
            lat_e7: position.lat,
            lon_e7: position.lon,
            alt_mm: position.alt,
            relative_alt_mm: position.relative_alt,
            vx: position.vx,
            vy: position.vy,
            vz: position.vz,
        },
        MavMessage::ATTITUDE(attitude) => LiveMessage::Attitude {
            time_boot_ms: attitude.time_boot_ms,
            roll: attitude.roll,
            pitch: attitude.pitch,
            yaw: attitude.yaw,
        },
        MavMessage::GPS_RAW_INT(gps) => LiveMessage::GpsRaw {
            time_usec: gps.time_usec,
            fix: ops_api::FixType::from_mavlink(gps.fix_type as u8),
            // PX4 copies the sea-level height into `alt_ellipsoid` when its receiver gives none
            // (HIL_GPS, v1.18), so the same millimetres say nothing about the ellipsoid.
            alt_ellipsoid_mm: (gps.alt_ellipsoid != 0 && gps.alt_ellipsoid != gps.alt)
                .then_some(gps.alt_ellipsoid),
            h_acc_mm: (gps.h_acc != 0).then_some(gps.h_acc),
            v_acc_mm: (gps.v_acc != 0).then_some(gps.v_acc),
        },
        MavMessage::MISSION_CURRENT(current) => LiveMessage::MissionCurrent {
            seq: current.seq,
            state: mission_state(current.mission_state),
        },
        MavMessage::CAMERA_TRIGGER(trigger) => LiveMessage::CameraTrigger {
            time_usec: trigger.time_usec,
            seq: trigger.seq,
        },
        MavMessage::GIMBAL_DEVICE_ATTITUDE_STATUS(gimbal) => LiveMessage::GimbalAttitude {
            time_boot_ms: gimbal.time_boot_ms,
            q: gimbal.q,
            flags: gimbal.flags.bits(),
        },
        _ => return None,
    };
    Some(LiveFrame {
        sysid,
        link: frame.link,
        component: frame.header.component_id,
        identity: identity.clone(),
        received: frame.received,
        message,
    })
}

impl InFlightPlans for UploadPlans {
    fn of_flight(&self, sysid: Sysid, armed_at_ms: i64) -> BoxFuture<'_, InFlightPlan> {
        Box::pin(async move {
            match self.flown(sysid, armed_at_ms).await {
                Some(Flown::NoCapture) => InFlightPlan::NoCapture,
                Some(Flown::Capture(flown)) => flight_capture(*flown)
                    .map_or(InFlightPlan::Unknown, |capture| {
                        InFlightPlan::Capture(Box::new(capture))
                    }),
                None => InFlightPlan::Unknown,
            }
        })
    }
}

fn flown_item(item: &UploadedItem) -> FlownItem {
    FlownItem {
        seq: item.seq,
        frame: item.frame,
        command: item.command,
        param1: item.param1,
        param2: item.param2,
        param3: item.param3,
        param4: item.param4,
        x: item.x,
        y: item.y,
        z: item.z,
    }
}

/// The flown capture with its place in the wire: from the item that points the camera for its
/// first line to its last pass's trigger off. `None` when the wire does not hold it as planned.
fn flight_capture(flown: FlownCapture) -> Option<FlightCapture> {
    let FlownCapture { held, step, plan } = flown;
    let path = step.path.as_ref()?;
    let trigger = match path.manifest.trigger {
        CaptureTrigger::Distance { m } => LiveTrigger::Distance { m },
        CaptureTrigger::Time { s } => LiveTrigger::Time { s },
    };
    let passes: Vec<_> = step
        .current_passes()?
        .iter()
        .filter(|pass| !pass.lines.is_empty() && pass.photo != PhotoTrigger::Off)
        .collect();
    let first = passes.first()?.lines.first()?.from;
    let span = capture_span(&held.wire, first, passes.len(), &trigger)?;
    let heights: Vec<f64> = passes
        .iter()
        .map(|pass| match pass.alt.frame {
            AltitudeFrame::Terrain | AltitudeFrame::Relative => Some(pass.alt.m),
            AltitudeFrame::Amsl => None,
        })
        .collect::<Option<_>>()?;
    let lowest = heights.iter().copied().fold(f64::INFINITY, f64::min);
    let highest = heights.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    Some(FlightCapture {
        plan,
        trigger,
        wire: held.wire.iter().map(flown_item).collect(),
        span,
        agl_m: (lowest, highest),
    })
}

/// Where the capture lies in the wire: from the gimbal and speed items before the waypoint that
/// starts its first line to the trigger off of its `passes`th photo pass.
fn capture_span(
    wire: &[UploadedItem],
    first: PlanPoint,
    passes: usize,
    trigger: &LiveTrigger,
) -> Option<RangeInclusive<u32>> {
    let is_trigger = |item: &UploadedItem, on: bool| {
        item.command == DO_SET_CAM_TRIGG_DIST && item.param1.is_some_and(|m| (m > 0.0) == on)
    };
    let at = |deg: f64| (deg * 1e7).round() as i64;
    let near = |item: &UploadedItem| {
        item.command == NAV_WAYPOINT
            && (i64::from(item.x) - at(first.lat_deg)).abs() <= SAME_POINT_E7
            && (i64::from(item.y) - at(first.lon_deg)).abs() <= SAME_POINT_E7
    };
    let on = (1..wire.len()).find(|&n| {
        is_trigger(&wire[n], true)
            && wire[..n]
                .iter()
                .rev()
                .find(|item| item.command == NAV_WAYPOINT)
                .is_some_and(near)
    });
    let mut start = match on {
        Some(on) => wire[..on].iter().rposition(near)?,
        None => wire.iter().position(near)?,
    };
    while start > 0 && matches!(wire[start - 1].command, DO_MOUNT_CONTROL | DO_CHANGE_SPEED) {
        start -= 1;
    }
    let end = match trigger {
        LiveTrigger::Distance { .. } => {
            wire[start..]
                .iter()
                .filter(|item| is_trigger(item, false))
                .nth(passes.checked_sub(1)?)?
                .seq
        }
        LiveTrigger::Time { .. } => wire.last()?.seq,
    };
    Some(wire[start].seq..=end)
}

#[cfg(test)]
#[path = "in_flight_tests.rs"]
mod tests;

#[cfg(test)]
mod span_tests {
    use super::*;

    fn item(seq: u32, command: u32, param1: Option<f64>, at: (f64, f64)) -> UploadedItem {
        UploadedItem {
            seq,
            frame: 3,
            command,
            current: 0,
            autocontinue: 1,
            param1,
            param2: None,
            param3: None,
            param4: None,
            x: (at.0 * 1e7).round() as i32,
            y: (at.1 * 1e7).round() as i32,
            z: Some(30.0),
        }
    }

    const LINE: (f64, f64) = (37.5001, 127.0001);
    const HOME: (f64, f64) = (37.5, 127.0);

    /// Takeoff, a transit through the first line's start, then two photo passes as
    /// `expand::pass_items` lays them out, and RTL.
    fn wire() -> Vec<UploadedItem> {
        let none = (0.0, 0.0);
        vec![
            item(0, 22, None, HOME),
            item(1, NAV_WAYPOINT, None, LINE),
            item(2, DO_MOUNT_CONTROL, Some(-90.0), none),
            item(3, NAV_WAYPOINT, None, LINE),
            item(4, DO_SET_CAM_TRIGG_DIST, Some(2.0), none),
            item(5, NAV_WAYPOINT, None, (37.5003, 127.0001)),
            item(6, DO_SET_CAM_TRIGG_DIST, Some(0.0), none),
            item(7, DO_MOUNT_CONTROL, Some(-60.0), none),
            item(8, NAV_WAYPOINT, None, (37.5003, 127.0003)),
            item(9, DO_SET_CAM_TRIGG_DIST, Some(2.0), none),
            item(10, NAV_WAYPOINT, None, (37.5001, 127.0003)),
            item(11, DO_SET_CAM_TRIGG_DIST, Some(0.0), none),
            item(12, 20, None, none),
        ]
    }

    fn first() -> PlanPoint {
        PlanPoint {
            lat_deg: LINE.0,
            lon_deg: LINE.1,
        }
    }

    #[test]
    fn the_span_runs_from_the_first_gimbal_to_the_last_passes_trigger_off() {
        let distance = LiveTrigger::Distance { m: 2.0 };
        assert_eq!(capture_span(&wire(), first(), 2, &distance), Some(2..=11));
        assert_eq!(capture_span(&wire(), first(), 1, &distance), Some(2..=6));
        assert_eq!(capture_span(&wire(), first(), 3, &distance), None);
    }

    #[test]
    fn a_wire_without_the_first_line_has_no_span() {
        let elsewhere = PlanPoint {
            lat_deg: 37.6,
            lon_deg: 127.1,
        };
        let distance = LiveTrigger::Distance { m: 2.0 };
        assert_eq!(capture_span(&wire(), elsewhere, 2, &distance), None);
    }
}

#[cfg(test)]
mod decode_tests {
    use ops_api::{LinkId, Stamp};
    use simi_mavlink::mavlink::MavHeader;
    use simi_mavlink::mavlink::dialects::ardupilotmega::{GPS_RAW_INT_DATA, GpsFixType};

    use super::*;

    fn ellipsoid_of(alt: i32, alt_ellipsoid: i32) -> Option<i32> {
        let frame = MavlinkFrame {
            link: LinkId::new(1),
            header: MavHeader {
                system_id: 1,
                component_id: 1,
                sequence: 0,
            },
            message: MavMessage::GPS_RAW_INT(GPS_RAW_INT_DATA {
                fix_type: GpsFixType::GPS_FIX_TYPE_RTK_FIXED,
                alt,
                alt_ellipsoid,
                ..GPS_RAW_INT_DATA::DEFAULT
            }),
            signed: false,
            received: Stamp::now(),
        };
        match live_frame(&frame, &IdentityState::Ok)?.message {
            LiveMessage::GpsRaw {
                alt_ellipsoid_mm, ..
            } => alt_ellipsoid_mm,
            other => panic!("GPS_RAW_INT decoded as {other:?}"),
        }
    }

    #[test]
    fn an_ellipsoid_height_equal_to_sea_level_is_no_ellipsoid_height() {
        assert_eq!(ellipsoid_of(39_623, 65_710), Some(65_710));
        assert_eq!(ellipsoid_of(39_623, 39_623), None);
        assert_eq!(ellipsoid_of(39_623, 0), None);
    }
}
