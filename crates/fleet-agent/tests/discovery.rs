//! Enrollment candidates from signed identity beacons.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use ed25519_dalek::{Signer as _, SigningKey};
use fleet_agent::discovery::{CANDIDATE_EXPIRY, Candidate, Discovery};
use simi_wire::beacon::BEACON_SCHEME;
use simi_wire::signing::{DeviceKey, b64url_encode};

const NOW_MS: u64 = 1_800_000_000_000;

fn beacon(key: &SigningKey, sysid: u8, timestamp_ms: u64) -> Vec<u8> {
    let device = DeviceKey::from_bytes(key.verifying_key().as_bytes()).unwrap();
    let message = [
        BEACON_SCHEME,
        device.device_id(),
        &device.public_key(),
        &sysid.to_string(),
        &timestamp_ms.to_string(),
    ]
    .join("\n");
    let signature = b64url_encode(&key.sign(message.as_bytes()).to_bytes());
    format!("{message}\n{signature}").into_bytes()
}

fn host(text: &str) -> IpAddr {
    text.parse().unwrap()
}

#[test]
fn candidates_change_only_when_a_device_appears_moves_or_goes_quiet() {
    let discovery = Discovery::default();
    let mut list = discovery.subscribe();
    let key = SigningKey::from_bytes(&[7; 32]);
    let device = DeviceKey::from_bytes(key.verifying_key().as_bytes()).unwrap();
    let start = Instant::now();

    assert!(discovery.observe(&beacon(&key, 3, NOW_MS), host("192.0.2.5"), NOW_MS, start));
    assert!(list.has_changed().unwrap());
    assert_eq!(
        **list.borrow_and_update(),
        [Candidate {
            device_id: device.device_id().to_owned(),
            public_key: device.public_key(),
            sysid: 3,
            host: "192.0.2.5".to_owned(),
        }]
    );

    let later = start + Duration::from_secs(1);
    assert!(discovery.observe(
        &beacon(&key, 3, NOW_MS + 1000),
        host("192.0.2.5"),
        NOW_MS + 1000,
        later
    ));
    assert!(
        !list.has_changed().unwrap(),
        "the same beacon again is no change"
    );

    assert!(
        !discovery.observe(
            &beacon(&key, 3, NOW_MS + 1000),
            host("192.0.2.5"),
            NOW_MS + 2000,
            later
        ),
        "a replayed beacon does not count"
    );
    assert!(
        !discovery.observe(
            &beacon(&key, 3, NOW_MS + 600_000),
            host("192.0.2.5"),
            NOW_MS + 2000,
            later
        ),
        "a beacon from a clock ten minutes off does not count"
    );
    let mut forged = beacon(&key, 4, NOW_MS + 3000);
    let at = forged.len() - 3;
    forged[at] ^= 1;
    assert!(!discovery.observe(&forged, host("192.0.2.5"), NOW_MS + 3000, later));
    for nowhere in [
        "127.0.0.1",
        "::ffff:127.0.0.1",
        "255.255.255.255",
        "0.0.0.0",
    ] {
        assert!(
            !discovery.observe(
                &beacon(&key, 3, NOW_MS + 3000),
                host(nowhere),
                NOW_MS + 3000,
                later
            ),
            "{nowhere} names no vehicle"
        );
    }
    assert!(
        !discovery.observe(b"\xfd\x09\x00", host("192.0.2.5"), NOW_MS, later),
        "MAVLink is not a beacon"
    );

    assert!(discovery.observe(
        &beacon(&key, 3, NOW_MS + 4000),
        host("192.0.2.6"),
        NOW_MS + 4000,
        later
    ));
    assert_eq!(
        list.borrow_and_update()[0].host,
        "192.0.2.6",
        "a move is a change"
    );

    discovery.sweep(later + CANDIDATE_EXPIRY - Duration::from_millis(1));
    assert!(!list.has_changed().unwrap());
    discovery.sweep(later + CANDIDATE_EXPIRY);
    assert!(
        list.borrow_and_update().is_empty(),
        "a quiet device leaves the list"
    );
}
