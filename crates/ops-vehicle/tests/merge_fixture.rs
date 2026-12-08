//! The merge against the old GCS, case by case (`parity/fixtures/telemetry/merge.json`). Each case
//! replays real MAVLink bytes and companion samples through a running fleet and compares the
//! snapshot with what the old telemetry store held after the same steps.

mod support;

use std::collections::BTreeMap;
use std::time::Duration;

use ops_api::{
    Altitude, Armed, Battery, FixType, GpsFix, Heading, IdentityState, Position, VehicleSnapshot,
    VehicleStatus, Velocity,
};
use ops_vehicle::DecodedTelemetry;
use serde::Deserialize;
use serde_json::{Map, Value};
use simi_mavlink::mavlink::MavlinkReader;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMessage;
use support::*;

const FIXTURE: &str = include_str!("../../../parity/fixtures/telemetry/merge.json");

#[derive(Deserialize)]
struct Fixture {
    tolerance: Tolerance,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Tolerance {
    deg: f64,
    m: f64,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    steps: Vec<Step>,
    expected: BTreeMap<u8, Option<Expected>>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Step {
    Mavlink {
        t: f64,
        sysid: u8,
        comp: u8,
        bytes: String,
    },
    Companion {
        t: f64,
        sysid: u8,
        decoded: Map<String, Value>,
    },
}

#[derive(Debug, Deserialize)]
struct Expected {
    mode: String,
    armed: Option<bool>,
    lat: Option<f64>,
    lon: Option<f64>,
    alt_m: Option<f64>,
    heading_deg: Option<f64>,
    ground_speed_m_s: Option<f64>,
    climb_rate_m_s: Option<f64>,
    battery_voltage: Option<f64>,
    battery_remaining: Option<f64>,
    battery_current_a: Option<f64>,
    gps_fix_type: Option<u8>,
    satellites: Option<u8>,
    home_lat: Option<f64>,
    home_lon: Option<f64>,
    home_alt_amsl_m: Option<f64>,
    status: Option<String>,
}

fn message(hex: &str) -> MavMessage {
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    MavlinkReader::new(bytes.as_slice())
        .read_any_message::<MavMessage>()
        .unwrap()
        .1
}

fn number(fields: &Map<String, Value>, name: &str) -> Option<f64> {
    fields.get(name).and_then(Value::as_f64)
}

/// The old companion adapter's output, field for field, in the new vocabulary.
fn companion(fields: &Map<String, Value>) -> Vec<DecodedTelemetry> {
    let mut telemetry = Vec::new();
    if let Some(armed) = fields.get("armed").and_then(Value::as_bool) {
        telemetry.push(DecodedTelemetry::Armed(if armed {
            Armed::Armed
        } else {
            Armed::Disarmed
        }));
    }
    if let Some(name) = fields.get("mode").and_then(Value::as_str) {
        telemetry.push(DecodedTelemetry::CompanionMode(name.to_owned()));
    }
    if let (Some(lat_deg), Some(lon_deg)) = (number(fields, "lat"), number(fields, "lon")) {
        telemetry.push(DecodedTelemetry::Position(Position { lat_deg, lon_deg }));
    }
    if let Some(above_home_m) = number(fields, "alt_m") {
        telemetry.push(DecodedTelemetry::Altitude(Altitude { above_home_m }));
    }
    if let Some(deg) = number(fields, "heading_deg") {
        telemetry.push(DecodedTelemetry::Heading(Heading { deg }));
    }
    if let (Some(ground_mps), Some(climb_mps)) = (
        number(fields, "ground_speed_m_s"),
        number(fields, "climb_rate_m_s"),
    ) {
        telemetry.push(DecodedTelemetry::Velocity(Velocity {
            ground_mps,
            climb_mps,
        }));
    }
    if let Some(battery) = fields.get("battery").and_then(Value::as_object) {
        telemetry.push(DecodedTelemetry::Battery(Battery {
            voltage_v: number(battery, "battery_voltage"),
            remaining_pct: number(battery, "battery_remaining"),
            current_a: number(battery, "battery_current_a"),
        }));
    }
    if let Some(fix) = fields.get("gps_fix_type").and_then(Value::as_u64) {
        telemetry.push(DecodedTelemetry::Gps(GpsFix {
            fix: FixType::from_mavlink(u8::try_from(fix).unwrap()),
            satellites: fields
                .get("satellites")
                .and_then(Value::as_u64)
                .map(|count| u8::try_from(count).unwrap()),
            // The old companion stream carried no HDOP.
            hdop: None,
        }));
    }
    telemetry
}

fn status_name(status: VehicleStatus) -> Option<&'static str> {
    match status {
        VehicleStatus::Unknown => None,
        VehicleStatus::Offline => Some("Offline"),
        VehicleStatus::Landed => Some("Landed"),
        VehicleStatus::Ready => Some("Ready"),
        VehicleStatus::Flying => Some("Flying"),
        VehicleStatus::Returning => Some("Returning"),
    }
}

struct Check<'a> {
    case: &'a str,
    sysid: u8,
    tolerance: &'a Tolerance,
    failures: Vec<String>,
}

impl Check<'_> {
    fn close(&mut self, field: &str, got: Option<f64>, want: Option<f64>, tolerance: f64) {
        let same = match (got, want) {
            (Some(got), Some(want)) => (got - want).abs() <= tolerance,
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.fail(field, &got, &want);
        }
    }

    fn equal<T: PartialEq + Copy + std::fmt::Debug>(&mut self, field: &str, got: T, want: T) {
        if got != want {
            self.fail(field, &got, &want);
        }
    }

    fn fail(&mut self, field: &str, got: &dyn std::fmt::Debug, want: &dyn std::fmt::Debug) {
        self.failures.push(format!(
            "{} sysid {} {field}: got {got:?}, old GCS {want:?}",
            self.case, self.sysid
        ));
    }

    fn snapshot(&mut self, got: &VehicleSnapshot, want: &Expected) {
        let (deg, m) = (self.tolerance.deg, self.tolerance.m);
        let mode = got
            .mode
            .value()
            .and_then(|mode| mode.name())
            .unwrap_or("UNKNOWN");
        self.equal("mode", mode, want.mode.as_str());
        let armed = got.armed.value().map(|(armed, _)| *armed == Armed::Armed);
        self.equal("armed", armed, want.armed);
        let position = got.position.value();
        self.close("lat", position.map(|p| p.lat_deg), want.lat, deg);
        self.close("lon", position.map(|p| p.lon_deg), want.lon, deg);
        let altitude = got.altitude.value().map(|a| a.above_home_m);
        self.close("alt_m", altitude, want.alt_m, m);
        let heading = got.heading.value().map(|h| h.deg);
        self.close("heading_deg", heading, want.heading_deg, deg);
        let velocity = got.velocity.value();
        let ground = velocity.map(|v| v.ground_mps);
        self.close("ground_speed_m_s", ground, want.ground_speed_m_s, m);
        let climb = velocity.map(|v| v.climb_mps);
        self.close("climb_rate_m_s", climb, want.climb_rate_m_s, m);
        let battery = got.battery.value();
        let voltage = battery.and_then(|b| b.voltage_v);
        self.close("battery_voltage", voltage, want.battery_voltage, m);
        let remaining = battery.and_then(|b| b.remaining_pct);
        self.close("battery_remaining", remaining, want.battery_remaining, m);
        let current = battery.and_then(|b| b.current_a);
        self.close("battery_current_a", current, want.battery_current_a, m);
        let gps = got.gps.value();
        self.equal(
            "gps_fix_type",
            gps.map(|g| g.fix.to_mavlink()),
            want.gps_fix_type,
        );
        self.equal(
            "satellites",
            gps.and_then(|g| g.satellites),
            want.satellites,
        );
        let home = got.home.as_ref();
        self.close(
            "home_lat",
            home.map(|h| h.position.lat_deg),
            want.home_lat,
            deg,
        );
        self.close(
            "home_lon",
            home.map(|h| h.position.lon_deg),
            want.home_lon,
            deg,
        );
        self.close(
            "home_alt_amsl_m",
            home.map(|h| h.amsl_m),
            want.home_alt_amsl_m,
            m,
        );
        self.equal("status", status_name(got.status), want.status.as_deref());
    }

    /// The old store held no state for a vehicle it never decoded anything from. The new fleet
    /// lists every vehicle the link manager routes, with nothing observed.
    fn unobserved(&mut self, got: &VehicleSnapshot) {
        let observed = got.armed.value().is_some()
            || got.mode.value().is_some()
            || got.position.value().is_some()
            || got.altitude.value().is_some()
            || got.battery.value().is_some()
            || got.gps.value().is_some()
            || got.home.is_some();
        self.equal("observed anything", observed, false);
        self.equal("status", got.status, VehicleStatus::Unknown);
    }
}

async fn run(case: &Case, tolerance: &Tolerance) -> Vec<String> {
    let rig = Rig::new();
    for id in case.expected.keys() {
        rig.identity(*id, IdentityState::Ok);
    }
    settle().await;
    let mut clock = 0.0;
    for step in &case.steps {
        let t = match step {
            Step::Mavlink { t, .. } | Step::Companion { t, .. } => *t,
        };
        advance(Duration::from_secs_f64(t - clock)).await;
        clock = t;
        match step {
            Step::Mavlink {
                sysid, comp, bytes, ..
            } => rig.send_from(L1, *sysid, *comp, message(bytes)),
            Step::Companion { sysid, decoded, .. } => rig
                .fleet
                .companion(support::sysid(*sysid), now(), companion(decoded))
                .unwrap(),
        }
        settle().await;
    }
    let mut check = Check {
        case: &case.name,
        sysid: 0,
        tolerance,
        failures: Vec::new(),
    };
    for (id, want) in &case.expected {
        check.sysid = *id;
        let got = rig.vehicle(*id);
        match want {
            Some(want) => check.snapshot(&got, want),
            None => check.unobserved(&got),
        }
    }
    check.failures
}

#[tokio::test(start_paused = true)]
async fn merge_prefers_source_by_rule() {
    let fixture: Fixture = serde_json::from_str(FIXTURE).unwrap();
    assert!(fixture.cases.len() >= 40, "fixture lost cases");
    let mut failures = Vec::new();
    for case in &fixture.cases {
        failures.extend(run(case, &fixture.tolerance).await);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
