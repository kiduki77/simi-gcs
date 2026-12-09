//! The fleet's readiness by team (spec FLT-10): every registered vehicle's readiness, as
//! `ops-vehicle` judged it (OPS-12), grouped into its team, with one status per team.
//!
//! A registered vehicle the fleet has not judged is `unknown`, never ready. A team is ready only
//! when it has members and every one is ready. A member that is not ready makes the team not
//! ready; otherwise a member that is unknown makes it unknown. The old GCS listed every
//! registered vehicle by sysid and had no team status; the vehicle list and its order match it
//! (`tests/readiness_fixture.rs`).
//!
//! [`spawn`] keeps the result current for the app stream. It recomputes only when the vehicles'
//! readiness, the registry or the teams change, and publishes only a different result. Readiness
//! itself is published at most once a second, so a telemetry frame never reaches this.
//! `GET /readiness` computes [`now`] instead, so it sees a team the moment its write returns.

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_api::Sysid;
use ops_api::readiness::{Outcome, Readiness, ReadinessBook, ReadinessStatus};
use serde::{Serialize, Serializer};
use tokio::sync::watch;
use utoipa::ToSchema;

use crate::{Registry, RegistryVehicle, Team, TeamId, VehicleColor};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemberStatus {
    Ready,
    NotReady,
    /// Unreachable, not judged yet, or a check could not be judged. Never a pass.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TeamStatus {
    /// Every member is ready.
    Ready,
    /// A member is not ready.
    NotReady,
    /// No member is not ready, but one is unknown.
    Unknown,
    /// The team has no members.
    Empty,
}

/// One registered vehicle's row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VehicleReadiness {
    #[serde(serialize_with = "sysid_number")]
    #[schema(value_type = u8, minimum = 1, maximum = 250)]
    pub sysid: Sysid,
    pub name: String,
    pub color: VehicleColor,
    pub status: MemberStatus,
    /// False when the fleet has not heard the vehicle since the server started, so no check was
    /// judged.
    pub judged: bool,
    /// The ids of the checks that failed.
    pub failed: Vec<&'static str>,
    /// The ids of the checks that could not be judged.
    pub unknown: Vec<&'static str>,
}

fn sysid_number<S: Serializer>(sysid: &Sysid, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u8(sysid.get())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct TeamReadiness {
    pub team: TeamId,
    pub name: String,
    pub color: VehicleColor,
    pub status: TeamStatus,
    /// By sysid.
    pub vehicles: Vec<VehicleReadiness>,
}

/// Every registered vehicle once: in its team, or in `unassigned`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct FleetReadiness {
    /// By name, ignoring case.
    pub teams: Vec<TeamReadiness>,
    /// Registered vehicles in no team, by sysid.
    pub unassigned: Vec<VehicleReadiness>,
}

impl FleetReadiness {
    /// Only the team `id`, or `None` when there is no such team.
    pub fn of_team(&self, id: &TeamId) -> Option<FleetReadiness> {
        let team = self.teams.iter().find(|team| &team.team == id)?;
        Some(FleetReadiness {
            teams: vec![team.clone()],
            unassigned: Vec::new(),
        })
    }
}

/// The fleet's readiness from each vehicle's, the registered vehicles and the teams. A team
/// member that is not registered is left out, as the old GCS did.
pub fn fleet_readiness(
    readiness: &[Readiness],
    vehicles: &BTreeMap<Sysid, RegistryVehicle>,
    teams: &BTreeMap<TeamId, Team>,
) -> FleetReadiness {
    let judged: BTreeMap<Sysid, &Readiness> = readiness.iter().map(|r| (r.sysid, r)).collect();
    let row = |vehicle: &RegistryVehicle| member(vehicle, judged.get(&vehicle.sysid).copied());
    let mut grouped: Vec<TeamReadiness> = teams
        .values()
        .map(|team| {
            let vehicles: Vec<VehicleReadiness> = team
                .members
                .iter()
                .filter_map(|sysid| vehicles.get(sysid))
                .map(row)
                .collect();
            TeamReadiness {
                team: team.id.clone(),
                name: team.name.clone(),
                color: team.color,
                status: team_status(&vehicles),
                vehicles,
            }
        })
        .collect();
    grouped.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.team.cmp(&b.team))
    });
    let unassigned = vehicles
        .values()
        .filter(|vehicle| {
            !teams
                .values()
                .any(|team| team.members.contains(&vehicle.sysid))
        })
        .map(row)
        .collect();
    FleetReadiness {
        teams: grouped,
        unassigned,
    }
}

fn member(vehicle: &RegistryVehicle, readiness: Option<&Readiness>) -> VehicleReadiness {
    let mut row = VehicleReadiness {
        sysid: vehicle.sysid,
        name: vehicle.name.as_str().to_owned(),
        color: vehicle.color,
        status: MemberStatus::Unknown,
        judged: false,
        failed: Vec::new(),
        unknown: Vec::new(),
    };
    let Some(readiness) = readiness else {
        return row;
    };
    row.judged = true;
    row.status = match readiness.status {
        ReadinessStatus::Ready => MemberStatus::Ready,
        ReadinessStatus::NotReady => MemberStatus::NotReady,
        ReadinessStatus::Unknown => MemberStatus::Unknown,
    };
    for check in &readiness.checks {
        match check.outcome {
            Outcome::Pass => {}
            Outcome::Fail { .. } => row.failed.push(check.id),
            Outcome::Unknown { .. } => row.unknown.push(check.id),
        }
    }
    row
}

fn team_status(members: &[VehicleReadiness]) -> TeamStatus {
    let any = |status| members.iter().any(|member| member.status == status);
    if members.is_empty() {
        TeamStatus::Empty
    } else if any(MemberStatus::NotReady) {
        TeamStatus::NotReady
    } else if any(MemberStatus::Unknown) {
        TeamStatus::Unknown
    } else {
        TeamStatus::Ready
    }
}

/// The fleet's readiness from the registry as committed and the vehicles' latest readiness.
pub fn now(readiness: &watch::Receiver<ReadinessBook>, registry: &Registry) -> FleetReadiness {
    judge(&readiness.borrow(), &registry.vehicles(), &registry.teams())
}

fn judge(
    readiness: &ReadinessBook,
    vehicles: &BTreeMap<Sysid, RegistryVehicle>,
    teams: &BTreeMap<TeamId, Team>,
) -> FleetReadiness {
    let judged: Vec<Readiness> = readiness.values().cloned().collect();
    fleet_readiness(&judged, vehicles, teams)
}

/// Publishes the fleet's readiness now, then each time it changes, while anyone listens.
pub fn spawn(
    mut readiness: watch::Receiver<ReadinessBook>,
    registry: &Registry,
) -> watch::Receiver<Arc<FleetReadiness>> {
    let mut vehicles = registry.subscribe();
    let mut teams = registry.subscribe_teams();
    let compute = move |readiness: &watch::Receiver<ReadinessBook>,
                        vehicles: &watch::Receiver<crate::RegisteredVehicles>,
                        teams: &watch::Receiver<crate::Teams>| {
        judge(&readiness.borrow(), &vehicles.borrow(), &teams.borrow())
    };
    let (tx, rx) = watch::channel(Arc::new(compute(&readiness, &vehicles, &teams)));
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = tx.closed() => return,
                () = changed(&mut readiness) => {}
                () = changed(&mut vehicles) => {}
                () = changed(&mut teams) => {}
            }
            let next = compute(&readiness, &vehicles, &teams);
            tx.send_if_modified(|current| {
                if **current == next {
                    return false;
                }
                *current = Arc::new(next);
                true
            });
        }
    });
    rx
}

/// The next change. An input whose sender is gone never changes again.
async fn changed<T>(input: &mut watch::Receiver<T>) {
    if input.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use ops_api::readiness::{Check, UnknownCause};

    use super::*;
    use crate::{Hardware, RegistryOrigin, VehicleName};

    fn sysid(n: u8) -> Sysid {
        Sysid::new(n).unwrap()
    }

    fn registered(sysids: &[u8]) -> BTreeMap<Sysid, RegistryVehicle> {
        sysids
            .iter()
            .map(|&n| {
                let vehicle = RegistryVehicle {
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
                };
                (vehicle.sysid, vehicle)
            })
            .collect()
    }

    fn team(name: &str, members: &[u8]) -> (TeamId, Team) {
        let id = TeamId::generate();
        let team = Team {
            id: id.clone(),
            name: name.to_owned(),
            color: VehicleColor::Red,
            members: members.iter().map(|&n| sysid(n)).collect::<BTreeSet<_>>(),
            created_at: 0,
            updated_at: 0,
        };
        (id, team)
    }

    fn judged(n: u8, status: ReadinessStatus) -> Readiness {
        let outcome = match status {
            ReadinessStatus::Ready => Outcome::Pass,
            ReadinessStatus::NotReady => Outcome::Fail {
                reason: "battery_low",
            },
            ReadinessStatus::Unknown => Outcome::Unknown {
                cause: UnknownCause::Unreachable,
                reason: "vehicle_unreachable",
            },
        };
        Readiness {
            sysid: sysid(n),
            status,
            checks: vec![
                Check::new("battery", outcome),
                Check::new("gps", Outcome::Pass),
            ],
        }
    }

    fn status_of(fleet: &FleetReadiness, name: &str) -> TeamStatus {
        fleet.teams.iter().find(|t| t.name == name).unwrap().status
    }

    #[test]
    fn a_team_is_ready_only_when_every_member_is() {
        use ReadinessStatus::{NotReady, Ready, Unknown};
        let vehicles = registered(&[1, 2, 3, 4, 5, 6, 7]);
        let teams: BTreeMap<_, _> = [
            team("ready", &[1, 2]),
            team("one unknown", &[1, 3]),
            team("one unseen", &[1, 7]),
            team("failed beats unknown", &[3, 4]),
            team("empty", &[]),
        ]
        .into_iter()
        .collect();
        let readiness = [
            judged(1, Ready),
            judged(2, Ready),
            judged(3, Unknown),
            judged(4, NotReady),
            judged(5, Ready),
        ];
        let fleet = fleet_readiness(&readiness, &vehicles, &teams);
        assert_eq!(status_of(&fleet, "ready"), TeamStatus::Ready);
        assert_eq!(status_of(&fleet, "one unknown"), TeamStatus::Unknown);
        assert_eq!(status_of(&fleet, "one unseen"), TeamStatus::Unknown);
        assert_eq!(
            status_of(&fleet, "failed beats unknown"),
            TeamStatus::NotReady
        );
        assert_eq!(status_of(&fleet, "empty"), TeamStatus::Empty);
        let unseen = &fleet
            .teams
            .iter()
            .find(|t| t.name == "one unseen")
            .unwrap()
            .vehicles[1];
        assert_eq!(
            (unseen.status, unseen.judged),
            (MemberStatus::Unknown, false)
        );
        let names: Vec<&str> = fleet.teams.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "empty",
                "failed beats unknown",
                "one unknown",
                "one unseen",
                "ready"
            ]
        );
        let unassigned: Vec<u8> = fleet.unassigned.iter().map(|v| v.sysid.get()).collect();
        assert_eq!(unassigned, [5, 6]);
        let failing = &fleet.teams[1].vehicles[1];
        assert_eq!(
            (failing.failed.as_slice(), failing.unknown.len()),
            (&["battery"][..], 0)
        );
    }

    #[test]
    fn unregistered_vehicles_and_members_are_left_out() {
        let vehicles = registered(&[2]);
        let teams: BTreeMap<_, _> = [team("a", &[2, 9])].into_iter().collect();
        let fleet = fleet_readiness(
            &[
                judged(9, ReadinessStatus::Ready),
                judged(2, ReadinessStatus::Ready),
            ],
            &vehicles,
            &teams,
        );
        let rows: Vec<u8> = fleet.teams[0]
            .vehicles
            .iter()
            .map(|v| v.sysid.get())
            .collect();
        assert_eq!(rows, [2]);
        assert!(fleet.unassigned.is_empty());
        assert_eq!(fleet.teams[0].status, TeamStatus::Ready);
    }
}
