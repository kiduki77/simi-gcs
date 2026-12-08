//! Enrollment candidates from signed identity beacons.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use ed25519_dalek::{Signer as _, SigningKey};
use fleet_agent::discovery::{
    CANDIDATE_EXPIRY, Candidate, Discovery, Dropped, MAX_CANDIDATES, MAX_CANDIDATES_PER_HOST,
    NEW_CANDIDATE_BURST, NEW_CANDIDATE_INTERVAL,
};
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
    assert!(
        !list.has_changed().unwrap(),
        "subscribers hear the list at the sweep"
    );
    discovery.sweep(start);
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
    discovery.sweep(later);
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
    discovery.sweep(later);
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

fn key(n: u32) -> SigningKey {
    let mut seed = [0; 32];
    seed[..4].copy_from_slice(&n.to_le_bytes());
    seed[31] = 1;
    SigningKey::from_bytes(&seed)
}

#[test]
fn a_reserved_sysid_is_no_candidate() {
    let discovery = Discovery::default();
    let now = Instant::now();
    for sysid in 251..=255 {
        assert!(
            !discovery.observe(
                &beacon(&key(1), sysid, NOW_MS),
                host("192.0.2.5"),
                NOW_MS,
                now
            ),
            "sysid {sysid} is not a vehicle's"
        );
    }
    assert!(discovery.observe(
        &beacon(&key(1), 250, NOW_MS),
        host("192.0.2.5"),
        NOW_MS,
        now
    ));
}

#[test]
fn one_address_holds_a_few_candidates_and_known_ones_keep_beaconing() {
    let discovery = Discovery::default();
    let now = Instant::now();
    let from = host("192.0.2.5");
    for n in 0..MAX_CANDIDATES_PER_HOST as u32 {
        assert!(discovery.observe(&beacon(&key(n), 3, NOW_MS), from, NOW_MS, now));
    }
    let extra = MAX_CANDIDATES_PER_HOST as u32;
    assert!(!discovery.observe(&beacon(&key(extra), 3, NOW_MS), from, NOW_MS, now));
    assert!(
        discovery.observe(
            &beacon(&key(extra), 3, NOW_MS),
            host("192.0.2.6"),
            NOW_MS,
            now
        ),
        "another address still has room"
    );
    assert!(
        discovery.observe(&beacon(&key(0), 3, NOW_MS + 1000), from, NOW_MS + 1000, now),
        "a device already listed is not new"
    );
    assert_eq!(
        discovery.dropped(),
        Dropped {
            host_full: 1,
            ..Dropped::default()
        }
    );
}

#[test]
fn new_device_ids_past_the_burst_wait_their_turn() {
    let discovery = Discovery::default();
    let start = Instant::now();
    let from = |n: u32| host(&format!("10.0.{}.{}", n / 200, n % 200 + 1));
    for n in 0..NEW_CANDIDATE_BURST {
        assert!(discovery.observe(&beacon(&key(n), 3, NOW_MS), from(n), NOW_MS, start));
    }
    let next = NEW_CANDIDATE_BURST;
    assert!(!discovery.observe(&beacon(&key(next), 3, NOW_MS), from(next), NOW_MS, start));
    assert_eq!(discovery.dropped().rate_limited, 1);
    let later = start + NEW_CANDIDATE_INTERVAL;
    assert!(discovery.observe(&beacon(&key(next), 3, NOW_MS), from(next), NOW_MS, later));
    assert!(!discovery.observe(
        &beacon(&key(next + 1), 3, NOW_MS),
        from(next + 1),
        NOW_MS,
        later
    ));
}

#[test]
fn a_flood_of_minted_keys_stops_at_the_list_cap() {
    let discovery = Discovery::default();
    let mut list = discovery.subscribe();
    let start = Instant::now();
    let flood = MAX_CANDIDATES as u32 + 20;
    let mut publishes = 0;
    for n in 0..flood {
        let now = start + NEW_CANDIDATE_INTERVAL * n;
        let from = host(&format!("10.1.{}.{}", n / 200, n % 200 + 1));
        discovery.observe(&beacon(&key(n), 3, NOW_MS), from, NOW_MS, now);
        if n % 10 == 9 {
            discovery.sweep(now);
            if list.has_changed().unwrap() {
                list.borrow_and_update();
                publishes += 1;
            }
        }
    }
    discovery.sweep(start + NEW_CANDIDATE_INTERVAL * flood);
    assert_eq!(list.borrow_and_update().len(), MAX_CANDIDATES);
    assert_eq!(discovery.dropped().list_full, 20);
    assert!(
        publishes <= flood as usize / 10,
        "one list per sweep, not one per new device ({publishes})"
    );
}

#[test]
fn a_sweep_publishes_many_changes_as_one_list() {
    let discovery = Discovery::default();
    let mut list = discovery.subscribe();
    let now = Instant::now();
    for n in 0..5 {
        let from = host(&format!("192.0.2.{}", n + 1));
        assert!(discovery.observe(&beacon(&key(n), 3, NOW_MS), from, NOW_MS, now));
    }
    assert!(!list.has_changed().unwrap());
    discovery.sweep(now);
    assert_eq!(list.borrow_and_update().len(), 5);
    discovery.sweep(now);
    assert!(!list.has_changed().unwrap(), "no change, no list");
}

#[test]
fn a_quiet_device_frees_its_place() {
    let discovery = Discovery::default();
    let start = Instant::now();
    let from = host("192.0.2.5");
    for n in 0..MAX_CANDIDATES_PER_HOST as u32 {
        assert!(discovery.observe(&beacon(&key(n), 3, NOW_MS), from, NOW_MS, start));
    }
    let extra = MAX_CANDIDATES_PER_HOST as u32;
    discovery.sweep(start + CANDIDATE_EXPIRY);
    let later_ms = NOW_MS + CANDIDATE_EXPIRY.as_millis() as u64;
    assert!(
        discovery.observe(
            &beacon(&key(extra), 3, later_ms),
            from,
            later_ms,
            start + CANDIDATE_EXPIRY
        ),
        "the expired ones no longer count against the address"
    );
}
