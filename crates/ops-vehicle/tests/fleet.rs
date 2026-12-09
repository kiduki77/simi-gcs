mod support;

use std::time::Duration;

use ops_api::{BoardId, Freshness, IdentityState, Position, Source, SwitchReason, VehicleStatus};
use ops_vehicle::{DecodedTelemetry, Delivery, VehicleEventKind};
use support::*;

fn restricted(routable: Vec<ops_api::LinkId>) -> IdentityState {
    IdentityState::Restricted {
        kept: BoardId::Uid(1),
        routable,
    }
}

#[tokio::test(start_paused = true)]
async fn stale_after_3s_offline_after_10s() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, position(375_000_000));
    settle().await;
    let first = rig.vehicle(1);
    let heard = first.position.at().unwrap();
    assert_eq!(first.status, VehicleStatus::Flying);

    advance(Duration::from_millis(2_999)).await;
    let vehicle = rig.vehicle(1);
    assert!(matches!(
        vehicle.position.as_of(now().mono),
        Freshness::Fresh { .. }
    ));
    assert_eq!(vehicle.status, VehicleStatus::Flying);

    advance(Duration::from_millis(1)).await;
    let vehicle = rig.vehicle(1);
    assert!(
        vehicle.updated.mono > first.updated.mono,
        "the actor's own timer published"
    );
    assert!(matches!(
        vehicle.position.as_of(now().mono),
        Freshness::Stale { .. }
    ));
    assert!(matches!(
        vehicle.armed.as_of(now().mono),
        Freshness::Stale { .. }
    ));
    assert_eq!(
        vehicle.status,
        VehicleStatus::Unknown,
        "stale armed is unknown"
    );

    advance(Duration::from_millis(6_999)).await;
    assert_eq!(rig.vehicle(1).status, VehicleStatus::Unknown);

    advance(Duration::from_millis(1)).await;
    let vehicle = rig.vehicle(1);
    assert_eq!(vehicle.status, VehicleStatus::Offline);
    assert_eq!(
        vehicle.position.at(),
        Some(heard),
        "losing the vehicle keeps its observations"
    );
    assert_eq!(lat_e7(&vehicle), Some(375_000_000));
}

#[tokio::test(start_paused = true)]
async fn dropped_events_counted() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    let mut lagging = rig.fleet.events();
    let mut reader = rig.fleet.events();
    let counter = tokio::spawn(async move {
        let mut seen = 0_u64;
        while let Some(delivery) = reader.recv().await {
            match delivery {
                Delivery::Event(_) => seen += 1,
                Delivery::Missed(_) => panic!("a reader that keeps up misses nothing"),
            }
        }
        seen
    });

    for round in 0..30 {
        for i in 0..100 {
            rig.send(L1, 1, heartbeat(GUIDED, (round * 100 + i) % 2 == 0));
        }
        settle().await;
    }
    drop(rig);
    let produced = counter.await.unwrap();

    let mut missed = 0;
    let mut delivered = 0;
    while let Some(delivery) = lagging.recv().await {
        match delivery {
            Delivery::Event(_) => delivered += 1,
            Delivery::Missed(count) => missed += count,
        }
    }
    assert!(produced > 3_000, "every toggle is an event: {produced}");
    assert!(missed > 0, "the lagging subscriber was told it lost events");
    assert_eq!(
        missed + delivered,
        produced,
        "every event is delivered or counted"
    );
}

#[tokio::test(start_paused = true)]
async fn telemetry_only_from_identity_allow_list() {
    let rig = Rig::new();
    rig.identity(11, restricted(vec![L1]));
    settle().await;
    assert!(rig.vehicle(11).position.value().is_none());

    rig.send(L2, 11, position(370_000_000));
    rig.send(L2, 11, heartbeat(GUIDED, true));
    settle().await;
    let vehicle = rig.vehicle(11);
    assert_eq!(
        lat_e7(&vehicle),
        None,
        "a link outside the allow-list may carry another board"
    );
    assert!(vehicle.armed.value().is_none());

    rig.send(L1, 11, position(371_000_000));
    settle().await;
    assert_eq!(lat_e7(&rig.vehicle(11)), Some(371_000_000));

    rig.send(L2, 11, position(370_000_000));
    settle().await;
    assert_eq!(lat_e7(&rig.vehicle(11)), Some(371_000_000));

    rig.identity(
        11,
        IdentityState::Conflict {
            links: vec![L1, L2],
        },
    );
    rig.send(L1, 11, position(372_000_000));
    settle().await;
    assert_eq!(
        lat_e7(&rig.vehicle(11)),
        Some(371_000_000),
        "in a conflict no link counts"
    );

    rig.identity(11, IdentityState::Ok);
    rig.send(L2, 11, position(373_000_000));
    settle().await;
    assert_eq!(
        lat_e7(&rig.vehicle(11)),
        Some(373_000_000),
        "an open identity takes every link"
    );

    // The manager publishes the identity change before the frames after it, with no gap here
    // for the fleet to run in between.
    rig.identity(11, restricted(vec![L1]));
    rig.send(L2, 11, position(374_000_000));
    settle().await;
    assert_eq!(lat_e7(&rig.vehicle(11)), Some(373_000_000));
}

#[tokio::test(start_paused = true)]
async fn frames_for_a_sysid_the_manager_does_not_list_feed_nothing() {
    let rig = Rig::new();
    rig.send(L1, 12, heartbeat(GUIDED, true));
    rig.send(L1, 12, position(370_000_000));
    settle().await;
    assert!(rig.snapshot(12).is_none());

    rig.identity(12, IdentityState::Ok);
    settle().await;
    let vehicle = rig.vehicle(12);
    assert!(
        vehicle.armed.value().is_none(),
        "earlier frames were not kept"
    );
    assert_eq!(vehicle.status, VehicleStatus::Unknown);
}

#[tokio::test(start_paused = true)]
async fn companion_leads_until_silent_then_mavlink_takes_over() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    let mut events = rig.fleet.events();
    rig.send(L1, 1, position(370_000_000));
    settle().await;
    assert_eq!(rig.vehicle(1).source.current, Source::Mavlink);

    let companion_position = Position {
        lat_deg: 37.1,
        lon_deg: 127.0,
    };
    rig.fleet
        .companion(
            sysid(1),
            now(),
            vec![DecodedTelemetry::Position(companion_position)],
        )
        .unwrap();
    settle().await;
    let vehicle = rig.vehicle(1);
    assert_eq!(vehicle.source.current, Source::Companion);
    assert_eq!(
        vehicle.source.switched.map(|switch| switch.reason),
        Some(SwitchReason::CompanionHeard)
    );
    assert_eq!(lat_e7(&vehicle), Some(371_000_000));

    rig.send(L1, 1, position(375_000_000));
    rig.send(L1, 1, home(374_000_000));
    settle().await;
    let vehicle = rig.vehicle(1);
    assert_eq!(
        lat_e7(&vehicle),
        Some(371_000_000),
        "MAVLink does not overwrite the companion"
    );
    assert!(
        vehicle.home.is_some(),
        "home is MAVLink's alone and still merges"
    );

    advance(Duration::from_secs(3)).await;
    let vehicle = rig.vehicle(1);
    assert_eq!(
        vehicle.source.current,
        Source::Mavlink,
        "the actor's timer fell back"
    );
    assert_eq!(
        vehicle.source.switched.map(|switch| switch.reason),
        Some(SwitchReason::CompanionSilent)
    );

    rig.send(L1, 1, position(376_000_000));
    settle().await;
    assert_eq!(lat_e7(&rig.vehicle(1)), Some(376_000_000));

    let mut switches = Vec::new();
    while let Ok(Some(delivery)) =
        tokio::time::timeout(Duration::from_millis(1), events.recv()).await
    {
        if let Delivery::Event(event) = delivery
            && let VehicleEventKind::SourceSwitched { to, reason } = event.kind
        {
            switches.push((to, reason));
        }
    }
    assert_eq!(
        switches,
        [
            (Source::Companion, SwitchReason::CompanionHeard),
            (Source::Mavlink, SwitchReason::CompanionSilent),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_vehicle_is_sim_exactly_while_only_sim_links_heard_it() {
    let rig = Rig::new();
    let run = ops_vehicle::SimRun {
        studio: "lab".to_owned(),
        run_id: "run-1".to_owned(),
    };
    rig.fleet.name_sim_run(sysid(1), Some(run));
    rig.view(1, IdentityState::Ok, true);
    settle().await;
    assert_eq!(
        rig.vehicle(1).origin,
        ops_api::VehicleOrigin::Sim {
            studio: "lab".to_owned(),
            run_id: "run-1".to_owned(),
        }
    );

    rig.view(1, IdentityState::Ok, false);
    settle().await;
    assert_eq!(
        rig.vehicle(1).origin,
        ops_api::VehicleOrigin::Real,
        "a real link heard it; the named run does not matter"
    );

    rig.view(2, IdentityState::Ok, false);
    rig.fleet.name_sim_run(
        sysid(2),
        Some(ops_vehicle::SimRun {
            studio: "lab".to_owned(),
            run_id: "run-2".to_owned(),
        }),
    );
    settle().await;
    assert_eq!(rig.vehicle(2).origin, ops_api::VehicleOrigin::Real);
}

#[tokio::test(start_paused = true)]
async fn a_new_link_epoch_begins_when_the_link_or_the_trusted_board_goes() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, false));
    settle().await;
    let first = rig.vehicle(1).link_epoch;
    rig.send(L1, 1, heartbeat(GUIDED, false));
    rig.identity(1, IdentityState::Ok);
    settle().await;
    assert_eq!(rig.vehicle(1).link_epoch, first, "heard on, same epoch");

    rig.lost(1);
    settle().await;
    let lost = rig.vehicle(1).link_epoch;
    assert_ne!(lost, first, "lost ends the epoch");
    rig.identity(1, IdentityState::Ok);
    settle().await;
    let back = rig.vehicle(1).link_epoch;
    assert_eq!(back, lost, "the epoch the vehicle came back in");

    rig.identity(
        1,
        IdentityState::Conflict {
            links: vec![L1, L2],
        },
    );
    settle().await;
    rig.identity(1, restricted(vec![L1]));
    settle().await;
    let kept = rig.vehicle(1).link_epoch;
    assert_ne!(kept, back, "a conflict ends the epoch");

    rig.identity(
        1,
        IdentityState::Restricted {
            kept: BoardId::Uid(2),
            routable: vec![L1],
        },
    );
    settle().await;
    assert_ne!(
        rig.vehicle(1).link_epoch,
        kept,
        "another kept board ends the epoch"
    );
}
