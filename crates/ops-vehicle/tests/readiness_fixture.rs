//! Alert thresholds, the SYS_STATUS sensor reading and the failsafe parameter table against the
//! old GCS (`parity/fixtures/telemetry/readiness.json`).
//!
//! The old alerts had no hysteresis. Each `alert` case starts with no alert standing, so it fixes
//! where an alert rises; where it clears again is new and `tests/alerts.rs` fixes it.

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_api::{
    Availabilities, Availability, Battery, FixType, Fresh, GpsFix, IdentityState, LinkId,
    LinkState, MavlinkFrame, Priority, Profile, RouteSummary, SensorState, Stamp, Sysid,
    VehicleOrigin, VehicleSnapshot,
};
use ops_vehicle::alerts::AlertBook;
use ops_vehicle::readiness::failsafe::{self, FailsafeReading, rules};
use ops_vehicle::{AlertKind, DecodedTelemetry, Outcome, decode};
use serde::Deserialize;
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavMessage, MavSysStatusSensor, SYS_STATUS_DATA,
};
use simi_mavlink::{Firmware, VehicleClass};

const FIXTURE: &str = include_str!("../../../parity/fixtures/telemetry/readiness.json");

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Case {
    Alert {
        battery_remaining: Option<f64>,
        gps_fix_type: Option<u8>,
        raised: Vec<String>,
    },
    Sensors {
        present: u32,
        enabled: u32,
        health: u32,
        states: BTreeMap<String, String>,
    },
    FailsafeRule {
        rule: String,
        firmware: String,
        param: String,
        values: BTreeMap<String, i64>,
    },
}

fn alive(at: Stamp) -> LinkState {
    LinkState::Alive {
        route: RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        },
        last_heartbeat: at,
    }
}

fn vehicle(at: Stamp) -> VehicleSnapshot {
    VehicleSnapshot::unobserved(
        Sysid::new(1).unwrap(),
        VehicleOrigin::Real,
        alive(at),
        IdentityState::Ok,
        Availabilities::from_fn(|_| Availability::Allowed),
        at,
    )
}

fn raised(battery: Option<f64>, fix: Option<u8>) -> Vec<String> {
    let now = Stamp::now();
    let mut snapshot = vehicle(now);
    if let Some(pct) = battery {
        snapshot.battery = Fresh::observed(
            Battery {
                voltage_v: None,
                remaining_pct: Some(pct),
                current_a: None,
            },
            now,
        );
    }
    if let Some(fix) = fix {
        snapshot.gps = Fresh::observed(
            GpsFix {
                fix: FixType::from_mavlink(fix),
                satellites: None,
                hdop: None,
            },
            now,
        );
    }
    let fleet = Arc::new(BTreeMap::from([(snapshot.sysid, Arc::new(snapshot))]));
    let mut book = AlertBook::default();
    book.judge(&fleet, &[], now);
    let mut names: Vec<String> = book
        .list()
        .iter()
        .map(|alert| match alert.kind {
            AlertKind::LowBattery => "low_battery",
            AlertKind::GpsLoss => "gps_loss",
            other => panic!("unexpected {other:?}"),
        })
        .map(str::to_owned)
        .collect();
    names.sort();
    names
}

fn sensor_states(present: u32, enabled: u32, health: u32) -> BTreeMap<String, String> {
    let frame = MavlinkFrame {
        link: LinkId::new(1),
        header: MavHeader {
            system_id: 1,
            component_id: 1,
            sequence: 0,
        },
        message: MavMessage::SYS_STATUS(SYS_STATUS_DATA {
            onboard_control_sensors_present: MavSysStatusSensor::from_bits_retain(present),
            onboard_control_sensors_enabled: MavSysStatusSensor::from_bits_retain(enabled),
            onboard_control_sensors_health: MavSysStatusSensor::from_bits_retain(health),
            ..SYS_STATUS_DATA::DEFAULT
        }),
        signed: false,
        received: Stamp::now(),
    };
    let sensors = decode(&frame)
        .unwrap()
        .telemetry
        .into_iter()
        .find_map(|telemetry| match telemetry {
            DecodedTelemetry::Sensors(sensors) => Some(sensors),
            _ => None,
        })
        .expect("SYS_STATUS carries sensors");
    let name = |state: SensorState| match state {
        SensorState::Ok => "ok",
        SensorState::Fail => "fail",
        SensorState::Absent => "absent",
        SensorState::Disabled => "disabled",
    };
    [
        ("gyro", sensors.gyro),
        ("accel", sensors.accel),
        ("mag", sensors.mag),
        ("baro", sensors.baro),
        ("gps", sensors.gps),
        ("ekf", sensors.ekf),
        ("rc", sensors.rc),
        ("prearm_check", sensors.prearm_check),
    ]
    .into_iter()
    .map(|(sensor, state)| (sensor.to_owned(), name(state).to_owned()))
    .collect()
}

/// The failsafe check's outcome for a reachable vehicle with these values.
fn failsafe_outcome(firmware: Firmware, values: [i64; 2]) -> Outcome {
    let now = Stamp::now();
    let mut snapshot = vehicle(now);
    snapshot.profile = Profile::Resolved {
        firmware,
        class: VehicleClass::Multicopter,
    };
    let reading = FailsafeReading {
        firmware,
        link_epoch: snapshot.link_epoch,
        at: now,
        values: Ok(values),
    };
    failsafe::check(&snapshot, Some(&reading)).outcome
}

/// Wizard answers that leave the failsafe without an action.
const OFF: [&str; 3] = ["disabled", "no_action", "warning_only"];

#[test]
fn readiness_matches_python() {
    let fixture: Fixture = serde_json::from_str(FIXTURE).unwrap();
    let mut failures = Vec::new();
    let mut counts = [0usize; 3];
    for case in &fixture.cases {
        match case {
            Case::Alert {
                battery_remaining,
                gps_fix_type,
                raised: want,
            } => {
                counts[0] += 1;
                let got = raised(*battery_remaining, *gps_fix_type);
                if &got != want {
                    failures.push(format!(
                        "battery {battery_remaining:?} fix {gps_fix_type:?}: {got:?}, old {want:?}"
                    ));
                }
            }
            Case::Sensors {
                present,
                enabled,
                health,
                states,
            } => {
                counts[1] += 1;
                let got = sensor_states(*present, *enabled, *health);
                if &got != states {
                    failures.push(format!(
                        "sensors {present:#x}/{enabled:#x}/{health:#x}: {got:?}, old {states:?}"
                    ));
                }
            }
            Case::FailsafeRule {
                rule,
                firmware,
                param,
                values,
            } => {
                counts[2] += 1;
                let firmware = match firmware.as_str() {
                    "ardupilot" => Firmware::ArduPilot,
                    "px4" => Firmware::Px4,
                    other => panic!("firmware {other}"),
                };
                let slot = match rule.as_str() {
                    "gcs_loss_action" => 0,
                    "low_battery_action" => 1,
                    other => panic!("rule {other}"),
                };
                let ours = rules(firmware)[slot];
                if ours.param != param {
                    failures.push(format!("{rule}: {} but old reads {param}", ours.param));
                }
                for (answer, value) in values {
                    let mut set = [1, 1];
                    set[slot] = *value;
                    let outcome = failsafe_outcome(firmware, set);
                    let off = OFF.contains(&answer.as_str());
                    let failed =
                        matches!(outcome, Outcome::Fail { reason } if reason == ours.reason);
                    if off != failed || (!off && outcome != Outcome::Pass) {
                        failures.push(format!("{param}={value} ({answer}): {outcome:?}"));
                    }
                }
            }
        }
    }
    assert!(
        counts.iter().all(|&n| n >= 4),
        "fixture lost cases: {counts:?}"
    );
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
