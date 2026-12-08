//! A link a Studio attached speaks for its own sysid alone and never stands in for a real
//! vehicle, on fake links and tokio's paused clock.

mod support;

use ops_api::{LinkControl, LinkId, LinkOrigin, LinkRole, LinkSpec};
use support::fleet::*;
use support::*;

async fn add(manager: &ops_link::LinkManager, spec: LinkSpec) -> LinkId {
    let id = manager.add_link(spec).await.unwrap();
    settle_all().await;
    id
}

fn sim(at: ops_api::LinkEndpoint, own: u8) -> LinkSpec {
    LinkSpec {
        origin: LinkOrigin::Sim { sysid: sysid(own) },
        ..spec(at, LinkRole::Primary, None)
    }
}

#[tokio::test(start_paused = true)]
async fn a_sim_link_is_heard_only_as_its_own_sysid() {
    let net = FakeNet::default();
    let manager = net.manager();
    let at = endpoint("127.0.0.1", 47100);
    let link = add(&manager, sim(at.clone(), 200)).await;
    let fake = net.link(&at);
    let mut frames = manager.subscribe_frames();

    fake.deliver(autopilot_heartbeat(7));
    fake.deliver(attitude(7));
    fake.deliver(autopilot_heartbeat(200));
    settle_all().await;

    assert!(vehicle(&manager, sysid(7)).is_none(), "7 is not the sim's");
    assert_eq!(route_link(&manager, sysid(200)), Some(link));
    while let Ok(frame) = frames.try_recv() {
        assert_eq!(
            frame.header.system_id, 200,
            "only the sim's own frames pass"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_real_link_takes_the_sysid_and_the_sim_never_gets_it_back() {
    let net = FakeNet::default();
    let manager = net.manager();
    let sim_at = endpoint("127.0.0.1", 47100);
    let sim_link = add(&manager, sim(sim_at.clone(), 200)).await;
    let sim_fake = net.link(&sim_at);
    sim_fake.deliver(autopilot_heartbeat(200));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(200)), Some(sim_link));

    let real_at = endpoint("10.0.0.1", 14550);
    let real_link = add(&manager, spec(real_at.clone(), LinkRole::Recovery, None)).await;
    net.link(&real_at).deliver(autopilot_heartbeat(200));
    settle_all().await;
    assert_eq!(
        route_link(&manager, sysid(200)),
        Some(real_link),
        "a recovery link outranks no one, yet the real vehicle wins"
    );

    let mut frames = manager.subscribe_frames();
    sim_fake.deliver(autopilot_heartbeat(200));
    sim_fake.deliver(attitude(200));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(200)), Some(real_link));
    while let Ok(frame) = frames.try_recv() {
        assert_ne!(
            frame.link, sim_link,
            "the sim link no longer speaks for 200"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_sim_link_opened_on_a_heard_sysid_never_speaks_for_it() {
    let net = FakeNet::default();
    let manager = net.manager();
    let real_at = endpoint("10.0.0.1", 14550);
    let real_link = add(&manager, spec(real_at.clone(), LinkRole::Recovery, None)).await;
    net.link(&real_at).deliver(autopilot_heartbeat(9));
    settle_all().await;

    let sim_at = endpoint("127.0.0.1", 47104);
    add(&manager, sim(sim_at.clone(), 9)).await;
    net.link(&sim_at).deliver(autopilot_heartbeat(9));
    settle_all().await;

    assert_eq!(route_link(&manager, sysid(9)), Some(real_link));
    let sim_status = manager
        .link_statuses()
        .into_iter()
        .find(|status| status.endpoint == sim_at)
        .unwrap();
    assert!(sim_status.vehicles.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_detached_sim_vehicle_is_forgotten_but_a_heard_one_is_not() {
    let net = FakeNet::default();
    let manager = net.manager();
    let at = endpoint("127.0.0.1", 47100);
    let link = add(&manager, sim(at.clone(), 200)).await;
    net.link(&at).deliver(autopilot_heartbeat(200));
    settle_all().await;

    assert_eq!(manager.forget_vehicle(sysid(200)).await, Ok(false));
    assert!(vehicle(&manager, sysid(200)).is_some());

    manager.remove_link(link).await.unwrap();
    settle_all().await;
    assert!(
        vehicle(&manager, sysid(200)).is_some(),
        "lost, still listed"
    );
    assert_eq!(manager.forget_vehicle(sysid(200)).await, Ok(true));
    assert!(vehicle(&manager, sysid(200)).is_none());
    assert_eq!(manager.forget_vehicle(sysid(200)).await, Ok(true));
}
