//! G4-09 design rows B1 and B2: the one airborne verdict (`ops_vehicle::status::airborne`, MIS-22)
//! over the vehicle's last armed state and altitude, and the upload refused on it before the
//! vehicle is read or written. Both crates meet only here.

#[path = "../../../crates/ops-mission/tests/safety_support/mod.rs"]
mod safety_support;
#[path = "../../../crates/ops-mission/tests/upload_support/mod.rs"]
mod upload_support;

use std::time::{Duration, Instant, SystemTime};

use ops_api::{Airborne, Altitude, Armed, ArmedBasis, Fresh, Stamp};
use ops_vehicle::status::{AIRBORNE_ALT_M, airborne};
use upload_support::{UploadRig, refusal};

fn stamps(now: Instant) -> (Stamp, Stamp) {
    let fresh = Stamp {
        wall: SystemTime::now(),
        mono: now,
    };
    let age = Duration::from_secs(60);
    let old = Stamp {
        wall: fresh.wall - age,
        mono: now.checked_sub(age).expect("a minute of uptime"),
    };
    (fresh, old)
}

fn armed(state: Armed, at: Stamp) -> Fresh<(Armed, ArmedBasis)> {
    Fresh::observed((state, ArmedBasis::Telemetry), at)
}

fn above_home(m: f64, at: Stamp) -> Fresh<Altitude> {
    Fresh::observed(Altitude { above_home_m: m }, at)
}

/// Refused before anything is read from or written to the vehicle.
async fn refused_untouched(up: &UploadRig, state: &str) {
    let (status, body) = up.upload_hop().await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "vehicle_airborne");
    assert_eq!(body["params"]["state"], state, "{body}");
    assert!(up.rig.lock().reads.is_empty(), "no parameter read");
    assert!(up.param_sets().is_empty(), "no parameter written");
    assert_eq!(up.uploads.homes_asked(), 0, "home not asked");
    assert!(up.uploads.logical().is_empty(), "no mission transaction");
    assert!(up.records().await.is_empty());
}

/// B1.
#[tokio::test]
async fn upload_refused_airborne() {
    let now = Instant::now();
    let (fresh, old) = stamps(now);
    let high = AIRBORNE_ALT_M + 4.0;
    for (armed_at, altitude_at) in [(fresh, fresh), (old, old), (fresh, old), (old, fresh)] {
        assert_eq!(
            airborne(
                &armed(Armed::Armed, armed_at),
                &above_home(high, altitude_at),
                now
            ),
            Airborne::Yes,
            "armed and high, at any age"
        );
    }

    let up = UploadRig::ardupilot().await;
    up.uploads.set_airborne(Airborne::Yes);
    refused_untouched(&up, "airborne").await;
}

/// B2. The identity half (an untrusted identity is `Unknown`) is the assembly port's; this test
/// covers the verdict and the refusal.
#[tokio::test]
async fn upload_airborne_unknown_refused() {
    let now = Instant::now();
    let (fresh, old) = stamps(now);
    let unknown_armed = Fresh::unknown();
    let unknown_altitude = Fresh::unknown();
    let low = AIRBORNE_ALT_M - 0.5;
    let cases = [
        ("armed unknown", unknown_armed, above_home(0.0, fresh)),
        (
            "armed, altitude unknown",
            armed(Armed::Armed, fresh),
            unknown_altitude,
        ),
        (
            "armed, low altitude stale",
            armed(Armed::Armed, fresh),
            above_home(low, old),
        ),
        (
            "armed stale, low altitude",
            armed(Armed::Armed, old),
            above_home(low, fresh),
        ),
        (
            "disarmed stale",
            armed(Armed::Disarmed, old),
            above_home(0.0, fresh),
        ),
    ];
    for (case, armed_state, altitude) in cases {
        assert_eq!(
            airborne(&armed_state, &altitude, now),
            Airborne::Unknown,
            "{case}"
        );
    }
    assert_eq!(
        airborne(&armed(Armed::Disarmed, fresh), &unknown_altitude, now),
        Airborne::No,
        "a fresh disarmed is on the ground"
    );
    assert_eq!(
        airborne(
            &armed(Armed::Armed, fresh),
            &above_home(AIRBORNE_ALT_M, fresh),
            now
        ),
        Airborne::No,
        "armed at the threshold, both fresh"
    );

    let up = UploadRig::ardupilot().await;
    up.uploads.set_airborne(Airborne::Unknown);
    refused_untouched(&up, "unknown").await;
}
