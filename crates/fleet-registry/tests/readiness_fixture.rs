//! The fleet readiness against the old GCS (`parity/fixtures/fleet/fleet_readiness.json`): which
//! vehicles it lists, each one's status, and the sysids each team lists.
//!
//! Each heard vehicle's readiness comes from the case's condition, as `ops-vehicle` would judge
//! it, not from the old answer. The old statuses map onto the new ones: `ready` is ready,
//! `disconnected` is unknown, `error` is not ready, and `degraded` is not ready when a check
//! failed and unknown otherwise. Team status is new and `src/readiness.rs` tests it.

use std::collections::{BTreeMap, BTreeSet};

use fleet_registry::readiness::{FleetReadiness, MemberStatus, VehicleReadiness, fleet_readiness};
use fleet_registry::{
    Hardware, RegistryOrigin, RegistryVehicle, Team, TeamId, VehicleColor, VehicleName,
};
use ops_api::Sysid;
use ops_api::readiness::{Check, Outcome, Readiness, ReadinessStatus, UnknownCause};
use serde::Deserialize;

const FIXTURE: &str = include_str!("../../../parity/fixtures/fleet/fleet_readiness.json");

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    registered: Vec<u8>,
    heard: BTreeMap<String, String>,
    teams: Vec<TeamCase>,
    vehicles: Vec<OldRow>,
    team_members: BTreeMap<String, Vec<u8>>,
}

#[derive(Deserialize)]
struct TeamCase {
    id: String,
    name: String,
    members: Vec<u8>,
}

#[derive(Deserialize)]
struct OldRow {
    sysid: u8,
    status: String,
    failed: Vec<String>,
}

fn sysid(n: u8) -> Sysid {
    Sysid::new(n).unwrap()
}

fn vehicle(n: u8) -> RegistryVehicle {
    RegistryVehicle {
        sysid: sysid(n),
        name: VehicleName::parse(&format!("v{n}")).unwrap(),
        color: VehicleColor::Blue,
        visible: true,
        notes: String::new(),
        hardware: Hardware::default(),
        registered_at: 0,
        updated_at: 0,
        design: None,
        origin: RegistryOrigin::Real,
    }
}

/// The readiness `ops-vehicle` gives a vehicle in this condition.
fn judged(n: u8, condition: &str) -> Readiness {
    let (status, outcome) = match condition {
        "ready" => (ReadinessStatus::Ready, Outcome::Pass),
        "unknown" => (
            ReadinessStatus::Unknown,
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason: "not_reported",
            },
        ),
        "failed" => (
            ReadinessStatus::NotReady,
            Outcome::Fail {
                reason: "battery_low",
            },
        ),
        "offline" => (
            ReadinessStatus::Unknown,
            Outcome::Unknown {
                cause: UnknownCause::Unreachable,
                reason: "vehicle_unreachable",
            },
        ),
        other => panic!("condition {other}"),
    };
    Readiness {
        sysid: sysid(n),
        status,
        checks: vec![Check::new("battery", outcome)],
    }
}

fn old_status(row: &OldRow) -> MemberStatus {
    match row.status.as_str() {
        "ready" => MemberStatus::Ready,
        "disconnected" => MemberStatus::Unknown,
        "error" => MemberStatus::NotReady,
        "degraded" if row.failed.is_empty() => MemberStatus::Unknown,
        "degraded" => MemberStatus::NotReady,
        other => panic!("old status {other}"),
    }
}

fn fleet_of(case: &Case) -> FleetReadiness {
    let vehicles: BTreeMap<Sysid, RegistryVehicle> = case
        .registered
        .iter()
        .map(|&n| (sysid(n), vehicle(n)))
        .collect();
    let teams: BTreeMap<TeamId, Team> = case
        .teams
        .iter()
        .map(|team| {
            let id = TeamId::parse(&team.id).unwrap();
            let members: BTreeSet<Sysid> = team.members.iter().map(|&n| sysid(n)).collect();
            let team = Team {
                id: id.clone(),
                name: team.name.clone(),
                color: VehicleColor::Blue,
                members,
                created_at: 0,
                updated_at: 0,
            };
            (id, team)
        })
        .collect();
    let readiness: Vec<Readiness> = case
        .heard
        .iter()
        .map(|(n, condition)| judged(n.parse().unwrap(), condition))
        .collect();
    fleet_readiness(&readiness, &vehicles, &teams)
}

fn sysids(rows: &[VehicleReadiness]) -> Vec<u8> {
    rows.iter().map(|row| row.sysid.get()).collect()
}

#[test]
fn fleet_readiness_matches_python() {
    let fixture: Fixture = serde_json::from_str(FIXTURE).unwrap();
    assert!(fixture.cases.len() >= 50, "fixture lost cases");
    let mut failures = Vec::new();
    let mut statuses = BTreeSet::new();
    for (index, case) in fixture.cases.iter().enumerate() {
        let fleet = fleet_of(case);
        let mut rows: Vec<&VehicleReadiness> = fleet
            .teams
            .iter()
            .flat_map(|team| &team.vehicles)
            .chain(&fleet.unassigned)
            .collect();
        rows.sort_by_key(|row| row.sysid);
        let ours: Vec<(u8, MemberStatus)> =
            rows.iter().map(|r| (r.sysid.get(), r.status)).collect();
        let old: Vec<(u8, MemberStatus)> = case
            .vehicles
            .iter()
            .map(|row| (row.sysid, old_status(row)))
            .collect();
        statuses.extend(old.iter().map(|(_, status)| format!("{status:?}")));
        if ours != old {
            failures.push(format!("case {index}: rows {ours:?}, old {old:?}"));
        }
        for team in &fleet.teams {
            let old = &case.team_members[team.team.as_str()];
            if &sysids(&team.vehicles) != old {
                failures.push(format!(
                    "case {index} team {}: {:?}, old {old:?}",
                    team.name,
                    sysids(&team.vehicles)
                ));
            }
        }
        if fleet.teams.len() != case.team_members.len() {
            failures.push(format!("case {index}: {} teams", fleet.teams.len()));
        }
    }
    assert_eq!(statuses.len(), 3, "every status is covered: {statuses:?}");
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
