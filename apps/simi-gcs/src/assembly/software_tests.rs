use serde_json::json;

use super::*;
use crate::assembly::models::CapabilityAnswer;
use crate::assembly::models::tests::{Fleet, companion, fleet, secs};

fn software_body(version: &str) -> CapabilityAnswer {
    CapabilityAnswer::Answered {
        status: 200,
        body: json!({
            "capabilities": ["ai_deploy", "software_deploy"],
            "software_version": version,
            "build_sha": "0123abc",
        })
        .to_string()
        .into_bytes(),
    }
}

fn facts_of(fleet: &Fleet) -> RegistrySoftwareFacts {
    RegistrySoftwareFacts {
        facts: Arc::new(RegistryFacts::new(
            fleet.registry.clone(),
            fleet.agents.clone(),
        )),
    }
}

fn row(vehicles: &[SoftwareVehicle], id: u8) -> &SoftwareVehicle {
    vehicles
        .iter()
        .find(|vehicle| vehicle.sysid.get() == id)
        .unwrap_or_else(|| panic!("no row for {id}: {vehicles:?}"))
}

fn version_of(vehicle: &SoftwareVehicle) -> Option<&str> {
    match &vehicle.observed {
        SoftwareObserved::Seen { report, .. } => report.software_version.as_deref(),
        _ => None,
    }
}

fn sysids(ids: &[u8]) -> Vec<Sysid> {
    ids.iter().map(|id| Sysid::new(*id).unwrap()).collect()
}

#[tokio::test]
async fn a_start_asks_only_its_targets() {
    let fleet = fleet().await;
    let (one, two) = (companion(1), companion(2));
    fleet.enroll(1, &one).await;
    fleet.enroll(2, &two).await;
    fleet
        .agents
        .script(&one, software_body("0.9.0"), Duration::ZERO);
    fleet
        .agents
        .script(&two, CapabilityAnswer::Unreachable, Duration::ZERO);
    let facts = facts_of(&fleet);

    let vehicles = facts.ask(sysids(&[1])).await.unwrap();
    let first = row(&vehicles, 1);
    assert_eq!(version_of(first), Some("0.9.0"));
    assert!(first.paired);
    assert_eq!(first.transfer, TransferTarget::Real);
    let SoftwareObserved::Seen { report, .. } = &first.observed else {
        unreachable!()
    };
    assert!(report.deploys_software(), "{report:?}");
    assert_eq!(report.build_sha.as_deref(), Some("0123abc"));
    assert_eq!(row(&vehicles, 2).observed, SoftwareObserved::Unanswered);
    assert_eq!(fleet.agents.calls_to(two.address), 0, "not a target");

    let vehicles = facts.ask(sysids(&[1, 2])).await.unwrap();
    assert_eq!(row(&vehicles, 2).observed, SoftwareObserved::Unanswered);
    assert_eq!(fleet.agents.calls_to(two.address), 1);

    fleet
        .agents
        .script(&one, CapabilityAnswer::Unreachable, Duration::ZERO);
    let vehicles = facts.ask(sysids(&[1])).await.unwrap();
    assert_eq!(
        row(&vehicles, 1).observed,
        SoftwareObserved::Unanswered,
        "a start judges only a fresh answer"
    );
    let cached = facts.cached().await.unwrap();
    assert_eq!(
        version_of(row(&cached, 1)),
        Some("0.9.0"),
        "the table keeps the last report"
    );
}

#[tokio::test]
async fn a_commit_asks_until_the_vehicle_answers() {
    let fleet = fleet().await;
    let one = companion(1);
    fleet.enroll(1, &one).await;
    fleet
        .agents
        .script(&one, software_body("0.9.0"), Duration::ZERO);
    let facts = facts_of(&fleet);
    facts.ask(sysids(&[1])).await.unwrap();
    fleet
        .agents
        .script(&one, CapabilityAnswer::Unreachable, Duration::ZERO);

    tokio::time::pause();
    facts.changed(Sysid::new(1).unwrap());
    tokio::time::sleep(secs(35)).await;
    assert_eq!(
        fleet.agents.calls_to(one.address),
        1 + 4,
        "asked at 0, 10, 20 and 30 s"
    );
    let cached = facts.cached().await.unwrap();
    assert_eq!(version_of(row(&cached, 1)), Some("0.9.0"));

    fleet
        .agents
        .script(&one, software_body("1.0.0"), Duration::ZERO);
    tokio::time::sleep(secs(100)).await;
    assert_eq!(
        fleet.agents.calls_to(one.address),
        1 + 5,
        "an answer ends the asks"
    );
    let cached = facts.cached().await.unwrap();
    assert_eq!(version_of(row(&cached, 1)), Some("1.0.0"));
}

#[tokio::test]
async fn a_commit_asks_for_two_minutes_at_most() {
    let fleet = fleet().await;
    let one = companion(1);
    fleet.enroll(1, &one).await;
    fleet
        .agents
        .script(&one, CapabilityAnswer::Unreachable, Duration::ZERO);
    let facts = facts_of(&fleet);

    tokio::time::pause();
    facts.changed(Sysid::new(1).unwrap());
    tokio::time::sleep(secs(600)).await;
    assert_eq!(
        fleet.agents.calls_to(one.address),
        13,
        "asked every 10 s from 0 to 120 s"
    );
}
