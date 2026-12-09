//! MAVLink signing per vehicle (spec FLT-23): every link verifies each signed vehicle with that
//! vehicle's keys and signs frames to it with its key, and an unsigned vehicle on the same link is
//! left alone.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::{
    LinkControl, LinkEndpoint, LinkRole, LinkSigningStatus, LinkState, LinkUnavailable, SendError,
    SigningFloors, SigningSave, SigningTimestampStore, TargetComponent,
};
use ops_link::{LinkManager, ManagerConfig, SIGNING_OBSERVATIONS_EVERY, SIGNING_PENDING};
use simi_mavlink::CommandLong;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavAutopilot, MavMessage, MavType, SETUP_SIGNING_DATA,
};
use support::fleet::*;
use support::*;

const KEY_A: [u8; 32] = [0xA1; 32];
const KEY_B: [u8; 32] = [0xB2; 32];
const KEY_C: [u8; 32] = [0xC3; 32];

fn hb() -> MavMessage {
    heartbeat_from(
        MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        MavType::MAV_TYPE_QUADROTOR,
    )
}

/// A manager with one primary link, after `vehicles` became the signing table.
async fn one_link(vehicles: &[(u8, ops_api::VehicleSigning)]) -> (FakeNet, LinkManager, FakeLink) {
    let net = FakeNet::default();
    let manager = net.manager();
    sign_vehicles(&manager, vehicles).await;
    let at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let link = net.link(&at);
    (net, manager, link)
}

/// Lets the links' observations reach the manager's published view.
async fn observations_published() {
    tokio::time::sleep(SIGNING_OBSERVATIONS_EVERY * 2).await;
    settle_all().await;
}

fn route_signed(manager: &LinkManager, vehicle: u8) -> Option<bool> {
    match vehicle_link(manager, vehicle)? {
        LinkState::Alive { route, .. } => Some(route.signed),
        LinkState::NeverSeen | LinkState::Lost { .. } => None,
    }
}

fn vehicle_link(manager: &LinkManager, vehicle: u8) -> Option<LinkState> {
    support::fleet::vehicle(manager, sysid(vehicle)).map(|vehicle| vehicle.link)
}

/// Every frame the GCS sent on `link` after `mark`, as bytes.
fn sent_bytes(link: &FakeLink, mark: usize) -> Vec<Vec<u8>> {
    let sent = link.io_log().into_iter().filter_map(|(_, io)| match io {
        Io::Sent(bytes) => Some(bytes),
        Io::Received => None,
    });
    sent.skip(mark).collect()
}

fn arm(manager: &LinkManager, vehicle: u8) -> tokio::task::JoinHandle<Result<(), SendError>> {
    let manager = manager.clone();
    tokio::spawn(async move {
        manager
            .send_command(
                sysid(vehicle),
                TargetComponent::Autopilot,
                CommandLong::arm().into(),
            )
            .await
    })
}

/// Frames to `vehicle` among `sent`.
fn to_vehicle(sent: &[Vec<u8>], vehicle: u8) -> Vec<&Vec<u8>> {
    let targets = |bytes: &&Vec<u8>| {
        decode(bytes)
            .iter()
            .any(|(_, m)| simi_mavlink::mavlink::Message::target_system_id(m) == Some(vehicle))
    };
    sent.iter().filter(targets).collect()
}

#[tokio::test(start_paused = true)]
async fn two_vehicles_on_one_link_are_each_verified_with_their_own_key() {
    let table = [
        (11, vehicle_keys(KEY_A, None, true)),
        (12, vehicle_keys(KEY_B, None, true)),
    ];
    let (_net, manager, link) = one_link(&table).await;
    link.deliver(signed(11, 1, &hb(), KEY_A, 1_000));
    link.deliver(signed(12, 1, &hb(), KEY_B, 1_000));
    settle_all().await;
    assert_eq!(route_signed(&manager, 11), Some(true));
    assert_eq!(route_signed(&manager, 12), Some(true));
    assert_eq!(
        manager.link_statuses()[0].signing,
        Some(LinkSigningStatus {
            verified: vec![sysid(11), sysid(12)],
            unverified: Vec::new(),
        })
    );

    let mark = sent_bytes(&link, 0).len();
    let _a = arm(&manager, 11);
    let _b = arm(&manager, 12);
    settle_all().await;
    let sent = sent_bytes(&link, mark);
    let (to_a, to_b) = (to_vehicle(&sent, 11), to_vehicle(&sent, 12));
    assert!(!to_a.is_empty() && to_a.iter().all(|bytes| signed_with(bytes, KEY_A)));
    assert!(!to_b.is_empty() && to_b.iter().all(|bytes| signed_with(bytes, KEY_B)));

    observations_published().await;
    let seen = observed(&manager, 11);
    assert_eq!(seen.signed_with.map(|(key, _)| key), Some(1));
    assert_eq!(
        (seen.counts.verified, seen.counts.bad_signature),
        (1, 0),
        "{seen:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_frame_signed_with_another_vehicles_key_is_a_bad_signature() {
    let table = [
        (11, vehicle_keys(KEY_A, None, true)),
        (12, vehicle_keys(KEY_B, None, true)),
    ];
    let (_net, manager, link) = one_link(&table).await;
    link.deliver(signed(11, 1, &hb(), KEY_B, 1_000));
    link.deliver(signed(12, 1, &hb(), KEY_B, 1_000));
    observations_published().await;
    assert_eq!(
        vehicle_link(&manager, 11),
        None,
        "vehicle 12's key is not 11's"
    );
    assert_eq!(route_signed(&manager, 12), Some(true));
    let seen = observed(&manager, 11);
    assert_eq!((seen.counts.bad_signature, seen.counts.verified), (1, 0));
    assert!(seen.last_bad_signature.is_some() && seen.signed_with.is_none());
    assert_eq!(observed(&manager, 12).counts.bad_signature, 0);
}

#[tokio::test(start_paused = true)]
async fn enforcing_one_vehicle_leaves_an_unsigned_vehicle_on_the_link_alone() {
    let (_net, manager, link) = one_link(&[(11, vehicle_keys(KEY_A, None, true))]).await;
    link.deliver(autopilot_heartbeat(11));
    link.deliver(autopilot_heartbeat(12));
    observations_published().await;
    assert_eq!(vehicle_link(&manager, 11), None, "11 enforces signing");
    assert_eq!(route_signed(&manager, 12), Some(false), "12 is unsigned");
    assert_eq!(manager.link_statuses()[0].signing, None);
    let seen = manager.signing_observations().borrow().clone();
    assert_eq!(seen[&sysid(11)].counts.unsigned, 1);
    assert_eq!(
        seen.keys().copied().collect::<Vec<_>>(),
        [sysid(11)],
        "only signed vehicles are observed"
    );

    let mark = sent_bytes(&link, 0).len();
    let sent = arm(&manager, 12);
    settle_all().await;
    assert!(
        !sent.is_finished(),
        "sent and waiting for its ACK, not held"
    );
    let frames = sent_bytes(&link, mark);
    let to_unsigned = to_vehicle(&frames, 12);
    assert!(!to_unsigned.is_empty() && to_unsigned.iter().all(|bytes| bytes[2] & 1 == 0));

    // Enforcement lifted for 11 alone: its unsigned frames count again.
    sign_vehicles(&manager, &[(11, vehicle_keys(KEY_A, None, false))]).await;
    link.deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(route_signed(&manager, 11), Some(false));
    assert_eq!(
        manager.link_statuses()[0].signing,
        Some(LinkSigningStatus {
            verified: Vec::new(),
            unverified: vec![sysid(11)],
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_link_added_later_starts_with_the_table_and_a_removed_vehicle_is_unsigned() {
    let (net, manager, _first) = one_link(&[(11, vehicle_keys(KEY_A, None, true))]).await;
    let at = endpoint("10.0.0.2", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Secondary))
        .await
        .unwrap();
    settle_all().await;
    let second = net.link(&at);
    second.deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(vehicle_link(&manager, 11), None);
    second.deliver(signed(11, 1, &hb(), KEY_A, 1_000));
    settle_all().await;
    assert_eq!(route_signed(&manager, 11), Some(true));

    sign_vehicles(&manager, &[]).await;
    second.deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(route_signed(&manager, 11), Some(false));
    assert!(manager.signing_observations().borrow().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_key_change_does_not_hold_a_verified_vehicle_again() {
    let (_net, manager, link) = one_link(&[(11, vehicle_keys(KEY_A, None, true))]).await;
    link.deliver(signed(11, 1, &hb(), KEY_A, 1_000));
    link.deliver(autopilot_heartbeat(12));
    settle_all().await;
    tokio::time::sleep(SIGNING_PENDING * 2).await;
    link.deliver(signed(11, 1, &hb(), KEY_A, 1_001));
    link.deliver(autopilot_heartbeat(12));
    settle_all().await;

    let next = [
        (11, vehicle_keys(KEY_A, Some(KEY_B), true)),
        (12, vehicle_keys(KEY_C, None, false)),
    ];
    sign_vehicles(&manager, &next).await;
    let mark = sent_bytes(&link, 0).len();
    let _armed = arm(&manager, 11);
    settle_all().await;
    assert_eq!(
        to_vehicle(&sent_bytes(&link, mark), 11).len(),
        1,
        "11 was verified before the key change"
    );
    let held = manager
        .send_command(
            sysid(12),
            TargetComponent::Autopilot,
            CommandLong::arm().into(),
        )
        .await;
    assert_eq!(
        held,
        Err(SendError::LinkUnavailable(LinkUnavailable::SigningPending)),
        "12 has just become a signed vehicle and was never verified"
    );
    link.deliver(signed(12, 1, &hb(), KEY_C, 1_000));
    settle_all().await;
    let mark = sent_bytes(&link, 0).len();
    let _armed = arm(&manager, 12);
    settle_all().await;
    let sent = sent_bytes(&link, mark);
    let to_twelve = to_vehicle(&sent, 12);
    assert!(to_twelve.len() == 1 && signed_with(to_twelve[0], KEY_C));
}

#[tokio::test(start_paused = true)]
async fn setup_signing_gives_the_vehicle_its_key() {
    let (_net, manager, link) = one_link(&[]).await;
    link.deliver(autopilot_heartbeat(11));
    settle_all().await;
    let setup_frames = |mark: usize| -> Vec<(Vec<u8>, SETUP_SIGNING_DATA)> {
        let sent = sent_bytes(&link, mark);
        let setups = sent.into_iter().filter_map(|bytes| {
            let (header, message) = decode(&bytes).pop()?;
            let MavMessage::SETUP_SIGNING(setup) = message else {
                return None;
            };
            assert_eq!((header.system_id, header.component_id), (255, 0));
            Some((bytes, setup))
        });
        setups.collect()
    };

    let (via, endpoint) = manager.signing_route(sysid(11)).await.unwrap();
    assert!(!endpoint.is_direct(), "a network link, not a cable");
    assert_eq!(manager.signing_route(sysid(12)).await, None);
    let elsewhere = ops_api::LinkId::new(via.get() + 1);
    assert_eq!(
        manager
            .setup_signing(sysid(11), versioned(KEY_A, 1), elsewhere)
            .await,
        Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute)),
        "the route is not on the link the caller judged"
    );
    let mark = sent_bytes(&link, 0).len();
    assert_eq!(
        manager
            .setup_signing(sysid(11), versioned(KEY_A, 1), via)
            .await,
        Ok(())
    );
    settle_all().await;
    let sent = setup_frames(mark);
    assert_eq!(sent.len(), 1);
    let (bytes, setup) = &sent[0];
    assert_eq!(
        (
            setup.target_system,
            setup.target_component,
            setup.secret_key
        ),
        (11, 1, KEY_A)
    );
    assert!(setup.initial_timestamp > 0, "our signing clock, not zero");
    assert_eq!(bytes[2] & 1, 0, "11 has no key yet, so nothing signs it");

    // The vehicle now signs with the key, and a key change is sent signed with the current key.
    sign_vehicles(&manager, &[(11, vehicle_keys(KEY_A, Some(KEY_B), false))]).await;
    link.deliver(signed(11, 1, &hb(), KEY_A, 1_000));
    settle_all().await;
    let mark = sent_bytes(&link, 0).len();
    assert_eq!(
        manager
            .setup_signing(sysid(11), versioned(KEY_B, 2), via)
            .await,
        Ok(())
    );
    settle_all().await;
    let sent = setup_frames(mark);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1.secret_key, KEY_B);
    assert!(signed_with(&sent[0].0, KEY_A));

    assert_eq!(
        manager
            .setup_signing(sysid(12), versioned(KEY_A, 1), via)
            .await,
        Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute))
    );

    // Two boards answer as 11 (A-15): the key goes to neither.
    link.deliver(signed(11, 1, &autopilot_version_of(1), KEY_A, 1_001));
    link.deliver(signed(11, 1, &autopilot_version_of(2), KEY_A, 1_002));
    settle_all().await;
    let mark = sent_bytes(&link, 0).len();
    assert_eq!(
        manager
            .setup_signing(sysid(11), versioned(KEY_B, 2), via)
            .await,
        Err(SendError::LinkUnavailable(
            LinkUnavailable::IdentityConflict
        ))
    );
    settle_all().await;
    assert!(setup_frames(mark).is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_unsigned_route_carries_nothing_once_its_vehicle_enforces() {
    let (_net, manager, link) = one_link(&[]).await;
    link.deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(route_signed(&manager, 11), Some(false));
    sign_vehicles(&manager, &[(11, vehicle_keys(KEY_A, None, true))]).await;
    assert_eq!(
        route_link(&manager, sysid(11)),
        None,
        "the route heard unsigned is gone the moment enforcement applies"
    );
    let refused = manager
        .send_command(
            sysid(11),
            TargetComponent::Autopilot,
            CommandLong::arm().into(),
        )
        .await;
    assert_eq!(
        refused,
        Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute))
    );
    link.deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(
        route_link(&manager, sysid(11)),
        None,
        "unsigned frames open nothing"
    );
    link.deliver(signed(11, 1, &hb(), KEY_A, 1_000));
    settle_all().await;
    assert_eq!(
        route_signed(&manager, 11),
        Some(true),
        "a verified HEARTBEAT opens it, signed"
    );
}

#[tokio::test(start_paused = true)]
async fn links_start_enforced_when_the_manager_starts_with_the_table() {
    let net = FakeNet::default();
    let table = signing_table(&[(11, vehicle_keys(KEY_A, None, true))]);
    let manager = net.manager_signed(None, table);
    let at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    net.link(&at).deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(
        route_link(&manager, sysid(11)),
        None,
        "no window before enforcement"
    );
}

#[tokio::test(start_paused = true)]
async fn a_vehicle_whose_key_is_missing_is_heard_on_no_link() {
    let net = FakeNet::default();
    let table: ops_api::SigningTable = [(sysid(11), ops_api::VehicleSigning::KeyMissing)]
        .into_iter()
        .collect();
    let manager = net.manager_signed(None, table);
    let at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let link = net.link(&at);
    link.deliver(autopilot_heartbeat(11));
    link.deliver(signed(11, 1, &hb(), KEY_A, 1_000));
    settle_all().await;
    assert_eq!(
        route_link(&manager, sysid(11)),
        None,
        "enforcement never fails open"
    );
    observations_published().await;
    let counts = observed(&manager, 11).counts;
    assert_eq!((counts.unsigned, counts.bad_signature), (1, 1));
}

fn autopilot_version_of(uid: u64) -> MavMessage {
    use simi_mavlink::mavlink::dialects::ardupilotmega::AUTOPILOT_VERSION_DATA;
    MavMessage::AUTOPILOT_VERSION(AUTOPILOT_VERSION_DATA {
        uid,
        ..AUTOPILOT_VERSION_DATA::DEFAULT
    })
}

#[tokio::test(start_paused = true)]
async fn observations_change_a_few_times_a_second_however_many_frames_arrive() {
    let (_net, manager, link) = one_link(&[(11, vehicle_keys(KEY_A, None, true))]).await;
    let mut seen = manager.signing_observations();
    seen.borrow_and_update();
    let mut changes = 0;
    for frame in 0..200u64 {
        link.deliver(signed(11, 1, &hb(), KEY_A, 1_000 + frame));
        tokio::time::sleep(Duration::from_millis(5)).await;
        if seen.has_changed().unwrap() {
            seen.borrow_and_update();
            changes += 1;
        }
    }
    observations_published().await;
    assert!(
        (2..=5).contains(&changes),
        "{changes} changes in one second"
    );
    assert_eq!(observed(&manager, 11).counts.verified, 200);
}

/// A store that records how each save was asked for.
#[derive(Default)]
struct RecordingStore {
    saves: Mutex<Vec<(SigningSave, SigningFloors)>>,
}

impl SigningTimestampStore for RecordingStore {
    fn save(&self, floors: &SigningFloors, how: SigningSave) {
        self.saves.lock().unwrap().push((how, floors.clone()));
    }
}

fn manager_on(net: &FakeNet, store: Arc<RecordingStore>) -> LinkManager {
    let connect = net.clone();
    LinkManager::spawn_with(
        ManagerConfig {
            stream_rates: ops_link::StreamRates::DEFAULT,
            discovery: None,
            signing: Default::default(),
            signing_floors: Default::default(),
            signing_timestamps: store,
        },
        move |endpoint: &LinkEndpoint| connect.link(endpoint),
    )
}

#[tokio::test(start_paused = true)]
async fn floors_are_saved_durably_at_a_key_change_and_on_request() {
    let store = Arc::new(RecordingStore::default());
    let net = FakeNet::default();
    let manager = manager_on(&net, store.clone());
    sign_vehicles(&manager, &[(11, vehicle_keys(KEY_A, None, true))]).await;
    let at = endpoint("10.0.0.1", 14550);
    let id = manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let link = net.link(&at);
    let durable = |store: &RecordingStore| -> Vec<u64> {
        let saves = store.saves.lock().unwrap();
        let newest = |saved: &SigningFloors| {
            let newest = saved.streams.values().copied().max().unwrap_or(0);
            newest.saturating_sub(signing_base())
        };
        let durable = saves.iter().filter(|(how, _)| *how == SigningSave::Durable);
        durable.map(|(_, saved)| newest(saved)).collect()
    };

    link.deliver(signed(11, 1, &hb(), KEY_A, 1_000));
    settle_all().await;
    sign_vehicles(&manager, &[(11, vehicle_keys(KEY_A, Some(KEY_B), true))]).await;
    store_settled().await;
    assert_eq!(durable(&store), [1_000], "a key change");

    link.deliver(signed(11, 1, &hb(), KEY_A, 1_001));
    settle_all().await;
    manager.save_signing_timestamps().await.unwrap();
    assert_eq!(
        durable(&store),
        [1_000, 1_001],
        "written when the call returns"
    );

    link.deliver(signed(11, 1, &hb(), KEY_A, 1_002));
    settle_all().await;
    manager.remove_link(id).await.unwrap();
    store_settled().await;
    assert_eq!(
        durable(&store),
        [1_000, 1_001],
        "a closing link keeps no floor of its own"
    );
}
