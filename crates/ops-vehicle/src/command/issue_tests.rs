//! What the issuer and the link manager must agree on (design 104, section 8).

use std::num::NonZeroU8;

use ops_api::{
    ArmedBasis, ComponentAddress, FieldGroup, Fresh, IdentityState, Source, Stamp, TargetIntel,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavMessage};

use super::*;
use crate::command::samples::every_command;
use crate::fence::FenceSet;

#[path = "../../tests/support/mod.rs"]
mod support;

use support::{L1, Rig, heartbeat, home, position, px4_heartbeat, settle, sysid};

/// The link manager's A-26 set (ops-link `EMERGENCY_COMMANDS`): what it never refuses for another
/// command in flight.
const EMERGENCY_ON_THE_WIRE: [MavCmd; 4] = [
    MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
    MavCmd::MAV_CMD_NAV_LAND,
    MavCmd::MAV_CMD_DO_SET_MODE,
    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
];

/// An ArduCopter flying in GUIDED with home, position, heading and a tracking companion known.
async fn flying() -> Arc<VehicleSnapshot> {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(4, true));
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, position(375_000_000));
    let address = |component| ComponentAddress {
        sysid: sysid(1),
        component: NonZeroU8::new(component).unwrap(),
    };
    rig.fleet
        .target_intel(
            sysid(1),
            Some(TargetIntel {
                available: true,
                pointing: true,
                tracking_component: Some(address(25)),
                gimbal_manager: Some(address(154)),
            }),
        )
        .await;
    settle().await;
    rig.vehicle(1)
}

/// Every frame an operator request puts on the wire, first to last (#125).
fn wire(vehicle: &VehicleSnapshot, command: &Command) -> Vec<Outgoing> {
    match frames(vehicle, command, None).unwrap_or_else(|error| panic!("{command:?}: {error:?}")) {
        Frames::One(outgoing) => vec![outgoing],
        // A message, not a command frame.
        Frames::Current(_) => vec![],
        Frames::ItemThenStart {
            item: Item::Frame(item),
            start,
        } => vec![item, start],
        Frames::ItemThenStart {
            item: Item::Current(_),
            start,
        } => vec![start],
    }
}

/// The contradiction mark rests on this: only a flight command can change the mode or armed state
/// an autopilot ACK reports, and every flight command goes to the autopilot, every frame of it.
#[tokio::test(start_paused = true)]
async fn every_flight_command_goes_to_the_autopilot() {
    let vehicle = flying().await;
    for command in every_command() {
        let flight = command.reach() == Reach::Flight;
        for outgoing in wire(&vehicle, &command) {
            let autopilot = outgoing.component == TargetComponent::Autopilot;
            assert_eq!(flight, autopilot, "{command:?}");
        }
    }
}

/// Spec A-26. The lane's emergency verbs are exactly the commands the link manager lets through
/// another command in flight, frame by frame.
#[tokio::test(start_paused = true)]
async fn every_emergency_verb_is_an_emergency_on_the_wire() {
    let vehicle = flying().await;
    for command in every_command() {
        for outgoing in wire(&vehicle, &command) {
            let on_the_wire = EMERGENCY_ON_THE_WIRE.contains(&outgoing.command.command());
            assert_eq!(command.emergency(), on_the_wire, "{command:?}");
        }
    }
}

/// #125, S5. ArduCopter 4.5.7 ignores MISSION_START's items and 4.6.3, 4.7.3 deny any but 0, so
/// the item frame sets the first item and the start frame never carries one.
#[tokio::test(start_paused = true)]
async fn a11_ardupilot_start_frame_never_carries_an_item() {
    let vehicle = flying().await;
    for first_item in [0, 1] {
        let command = Command::MissionStart {
            first_item: ItemNo(first_item),
        };
        let Ok(Frames::ItemThenStart {
            item: Item::Frame(item),
            start,
        }) = frames(&vehicle, &command, None)
        else {
            panic!("first_item {first_item}: an ArduCopter start is two frames");
        };
        assert_eq!(item.component, TargetComponent::Autopilot);
        assert_eq!(
            item.command.wire(),
            MavCommand::from(CommandLong::set_mission_current(0)).wire(),
            "first_item {first_item}"
        );
        assert_eq!(start.component, TargetComponent::Autopilot);
        assert_eq!(
            start.command.wire(),
            MavCommand::from(CommandLong::mission_start(0)).wire(),
            "first_item {first_item}"
        );
    }
    let later = Command::MissionStart {
        first_item: ItemNo(2),
    };
    assert_eq!(
        frames(&vehicle, &later, None).err(),
        Some(IssueError::Rejected(RejectReason::InvalidParam(
            ops_api::ParamFault::FirstItemUnsupported
        )))
    );
}

/// PX4 MISSION: main mode AUTO, sub mode MISSION.
const PX4_MISSION: u32 = (4 << 16) | (4 << 24);
/// PX4 LOITER: main mode AUTO, sub mode LOITER.
const PX4_LOITER: u32 = (4 << 16) | (3 << 24);

/// A PX4 vehicle seen armed in `custom_mode` 20 m above home, its identity trusted.
async fn px4(custom_mode: u32) -> Arc<VehicleSnapshot> {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, px4_heartbeat(custom_mode, true));
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, position(375_000_000));
    settle().await;
    rig.vehicle(1)
}

/// #126 M50, M43. A PX4 start moves its first item with a message, so the one frame it puts on
/// the wire is DO_SET_MODE(MISSION), byte for byte a PX4 continue's frame, which never arms. The
/// link resends it as a mode change and lets it through another command in flight, as it does a
/// continue. The lane and validation still count mission_start as no emergency verb (A-26).
#[tokio::test(start_paused = true)]
async fn a11_px4_start_frame_is_the_continue_frame() {
    let vehicle = px4(PX4_LOITER).await;
    let resume = encode(&vehicle, &Command::Continue, None).expect("a PX4 continue");
    for first_item in [0, 3] {
        let command = Command::MissionStart {
            first_item: ItemNo(first_item),
        };
        let Ok(Frames::ItemThenStart {
            item: Item::Current(item),
            start,
        }) = frames(&vehicle, &command, None)
        else {
            panic!(
                "first_item {first_item}: a PX4 start moves its item with a message, then starts"
            );
        };
        assert_eq!(item, ItemNo(first_item));
        assert_eq!(start.component, TargetComponent::Autopilot);
        assert_eq!(
            start.command.wire(),
            resume.command.wire(),
            "first_item {first_item}: the start frame is the continue frame"
        );
        let MavMessage::COMMAND_LONG(mode) = start.command.to_message(simi_mavlink::Target {
            system: 1,
            component: 1,
        }) else {
            panic!("first_item {first_item}: a COMMAND_LONG");
        };
        assert_eq!(mode.command, MavCmd::MAV_CMD_DO_SET_MODE);
        assert_eq!((mode.param2, mode.param3), (4.0, 4.0), "PX4 MISSION");
        assert!(
            frames(&vehicle, &command, None)
                .ok()
                .and_then(Frames::first)
                .is_none(),
            "first_item {first_item}: the request begins with a message, so its arrival keeps no copy"
        );
        assert_eq!(
            encode(&vehicle, &command, None)
                .expect("a resume's start")
                .command
                .wire(),
            resume.command.wire(),
            "first_item {first_item}: a resume's one-frame start is the same frame"
        );
        assert!(!command.emergency(), "mission_start is no emergency verb");
        assert!(
            EMERGENCY_ON_THE_WIRE.contains(&start.command.command()),
            "the link lets the start frame through another command in flight, as a continue"
        );
    }
}

/// `vehicle` with its armed observation moved `age` before the snapshot was taken.
fn armed_aged(
    vehicle: &VehicleSnapshot,
    armed: Armed,
    age: std::time::Duration,
) -> VehicleSnapshot {
    let mut aged = vehicle.clone();
    let at = Stamp {
        wall: vehicle.updated.wall - age,
        mono: vehicle.updated.mono - age,
    };
    aged.armed = Fresh::observed((armed, ArmedBasis::Telemetry), at);
    aged
}

/// #126 M22, I3. A resume's start (G4-12) skips only the mission mode refusal, which comes last.
/// The PX4 armed rule comes before it, so a resume never starts a vehicle not seen armed just
/// now, nor one whose armed state the companion computer reports.
#[tokio::test(start_paused = true)]
async fn a11_a_resume_skips_only_the_mission_mode_refusal() {
    let flying = px4(PX4_MISSION).await;
    let fences = Fences::Loaded(Arc::new(FenceSet::default()));
    let start = Command::MissionStart {
        first_item: ItemNo(3),
    };
    let judge = |vehicle: &VehicleSnapshot, starter| {
        validate_for(
            vehicle,
            &start,
            &fences,
            Ceiling::NotRead,
            vehicle.updated.mono,
            starter,
        )
        .map(drop)
    };
    let mut companion = (*flying).clone();
    companion.source.current = Source::Companion;
    for (case, vehicle, expected) in [
        ("seen armed in MISSION just now", (*flying).clone(), Ok(())),
        (
            "armed seen 3 s ago, MISSION just now",
            armed_aged(&flying, Armed::Armed, crate::fresh::STALE_AFTER),
            Err(RejectReason::Stale(FieldGroup::Armed)),
        ),
        (
            "seen disarmed in MISSION just now",
            armed_aged(&flying, Armed::Disarmed, std::time::Duration::ZERO),
            Err(RejectReason::Disarmed),
        ),
        (
            "the companion computer leads",
            companion,
            Err(RejectReason::Unknown(FieldGroup::Armed)),
        ),
    ] {
        assert_eq!(judge(&vehicle, Starter::Resume), expected, "{case}");
    }
    assert!(
        matches!(
            judge(&flying, Starter::Operator),
            Err(RejectReason::InMissionMode { .. })
        ),
        "an operator start still refuses the mission mode"
    );
}
