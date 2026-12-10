//! What the issuer and the link manager must agree on (design 104, section 8).

use std::num::NonZeroU8;

use ops_api::{ComponentAddress, IdentityState, TargetIntel};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;

use super::*;
use crate::command::samples::every_command;

#[path = "../../tests/support/mod.rs"]
mod support;

use support::{L1, Rig, heartbeat, home, position, settle, sysid};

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

fn wire(vehicle: &VehicleSnapshot, command: &Command) -> Outgoing {
    encode(vehicle, command, None).unwrap_or_else(|error| panic!("{command:?}: {error:?}"))
}

/// The contradiction mark rests on this: only a flight command can change the mode or armed state
/// an autopilot ACK reports, and every flight command goes to the autopilot.
#[tokio::test(start_paused = true)]
async fn every_flight_command_goes_to_the_autopilot() {
    let vehicle = flying().await;
    for command in every_command() {
        let flight = command.reach() == Reach::Flight;
        let autopilot = wire(&vehicle, &command).component == TargetComponent::Autopilot;
        assert_eq!(flight, autopilot, "{command:?}");
    }
}

/// Spec A-26. The lane's emergency verbs are exactly the commands the link manager lets through
/// another command in flight.
#[tokio::test(start_paused = true)]
async fn every_emergency_verb_is_an_emergency_on_the_wire() {
    let vehicle = flying().await;
    for command in every_command() {
        let on_the_wire =
            EMERGENCY_ON_THE_WIRE.contains(&wire(&vehicle, &command).command.command());
        assert_eq!(command.emergency(), on_the_wire, "{command:?}");
    }
}
