//! Vehicle teams (spec FLT-09): named, colored groups of registered vehicles. Operators read
//! them; admins change them. A vehicle is in at most one team, and in it once.
//!
//! An admin sets a team's name, color and members in one request, written in one transaction
//! with its audit row, so a failed save changes nothing. A member taken from another team
//! leaves that team in the same transaction, as the old GCS did, and the row says where it
//! came from. Every row names the vehicles it touched in `sysids`, so each vehicle's history
//! shows when it joined or left a team.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ops_api::Sysid;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::json;
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::{self, Connection, params};
use simi_store::{Durability, StoreError};
use utoipa::ToSchema;

use crate::payload::uuid_id;
use crate::{RegisteredVehicles, Registry, RegistryError, VehicleColor, bad_column, now_ms};

const CREATE: EventKind = EventKind::setting("fleet.team.create");
const UPDATE: EventKind = EventKind::setting("fleet.team.update");
const DELETE: EventKind = EventKind::setting("fleet.team.delete");

uuid_id!(TeamId);

pub const MAX_TEAM_NAME_CHARS: usize = 100;

/// Every team by id.
pub type Teams = Arc<BTreeMap<TeamId, Team>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Team {
    pub id: TeamId,
    pub name: String,
    /// From the same palette as vehicle colors.
    pub color: VehicleColor,
    /// Registered sysids, ascending.
    #[serde(serialize_with = "sysid_numbers")]
    #[schema(value_type = Vec<u8>)]
    pub members: BTreeSet<Sysid>,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Unix milliseconds.
    pub updated_at: i64,
}

fn sysid_numbers<S: Serializer>(
    sysids: &BTreeSet<Sysid>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(sysids.iter().map(|sysid| sysid.get()))
}

/// A whole team as an admin saves it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TeamInput {
    /// Trimmed, 1 to 100 characters, no control characters. Unique ignoring case.
    pub name: String,
    pub color: VehicleColor,
    /// Registered sysids, each once. A vehicle in another team moves to this one.
    pub members: Vec<u8>,
}

/// The name and members `input` asks for, checked against the registry and the other teams.
fn checked(
    input: &TeamInput,
    vehicles: &RegisteredVehicles,
    teams: &Teams,
    id: Option<&TeamId>,
) -> Result<(String, BTreeSet<Sysid>), RegistryError> {
    let name = input.name.trim();
    let chars = name.chars().count();
    if chars == 0 || chars > MAX_TEAM_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(RegistryError::InvalidTeamName);
    }
    let taken = teams
        .values()
        .any(|other| Some(&other.id) != id && other.name.eq_ignore_ascii_case(name));
    if taken {
        return Err(RegistryError::TeamNameTaken);
    }
    let mut members = BTreeSet::new();
    let mut unregistered = Vec::new();
    for &number in &input.members {
        match Sysid::new(number).filter(|sysid| vehicles.contains_key(sysid)) {
            None => unregistered.push(number),
            Some(sysid) => {
                if !members.insert(sysid) {
                    return Err(RegistryError::DuplicateTeamMember(number));
                }
            }
        }
    }
    if !unregistered.is_empty() {
        unregistered.sort_unstable();
        unregistered.dedup();
        return Err(RegistryError::TeamMemberNotRegistered(unregistered));
    }
    Ok((name.to_owned(), members))
}

pub(crate) fn load_teams(conn: &Connection) -> rusqlite::Result<BTreeMap<TeamId, Team>> {
    let mut statement =
        conn.prepare("SELECT id, name, color, created_at, updated_at FROM teams")?;
    let mut teams = statement
        .query_map([], |row| {
            let id: String = row.get(0)?;
            let color: String = row.get(2)?;
            Ok(Team {
                id: TeamId::parse(&id).ok_or_else(|| bad_column(0, format!("team id {id}")))?,
                name: row.get(1)?,
                color: VehicleColor::parse(&color)
                    .ok_or_else(|| bad_column(2, format!("color {color}")))?,
                members: BTreeSet::new(),
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
            })
        })?
        .map(|team| team.map(|team| (team.id.clone(), team)))
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let mut statement = conn.prepare("SELECT sysid, team_id FROM team_members")?;
    let members = statement.query_map([], |row| {
        let sysid: u8 = row.get(0)?;
        let team: String = row.get(1)?;
        Ok((
            Sysid::new(sysid).ok_or_else(|| bad_column(0, format!("sysid {sysid}")))?,
            team,
        ))
    })?;
    for member in members {
        let (sysid, team) = member?;
        let Some(team) = TeamId::parse(&team).and_then(|id| teams.get_mut(&id)) else {
            return Err(bad_column(1, format!("member of team {team}")));
        };
        team.members.insert(sysid);
    }
    Ok(teams)
}

impl Registry {
    /// The teams now, then after every committed change.
    pub fn subscribe_teams(&self) -> tokio::sync::watch::Receiver<Teams> {
        self.inner.teams.subscribe()
    }

    pub fn teams(&self) -> Teams {
        self.inner.teams.borrow().clone()
    }

    /// Creates a team, audited in the same transaction.
    pub async fn create_team(&self, input: TeamInput, actor: Actor) -> Result<Team, RegistryError> {
        let _write = self.inner.writes.lock().await;
        let (name, members) = checked(&input, &self.vehicles(), &self.teams(), None)?;
        let now = now_ms();
        let team = Team {
            id: TeamId::generate(),
            name,
            color: input.color,
            members,
            created_at: now,
            updated_at: now,
        };
        self.save_team(CREATE, team, &BTreeSet::new(), actor).await
    }

    /// Replaces a team's name, color and members, audited in the same transaction.
    pub async fn update_team(
        &self,
        id: &TeamId,
        input: TeamInput,
        actor: Actor,
    ) -> Result<Team, RegistryError> {
        let _write = self.inner.writes.lock().await;
        let teams = self.teams();
        let current = teams.get(id).ok_or(RegistryError::TeamNotFound)?;
        let (name, members) = checked(&input, &self.vehicles(), &teams, Some(id))?;
        let team = Team {
            id: id.clone(),
            name,
            color: input.color,
            members,
            created_at: current.created_at,
            updated_at: now_ms(),
        };
        self.save_team(UPDATE, team, &current.members, actor).await
    }

    /// Deletes a team, audited in the same transaction. Its vehicles stay registered, in no team.
    pub async fn delete_team(&self, id: &TeamId, actor: Actor) -> Result<Team, RegistryError> {
        let _write = self.inner.writes.lock().await;
        let team = self
            .teams()
            .get(id)
            .cloned()
            .ok_or(RegistryError::TeamNotFound)?;
        let audited = json!({
            "team": team.id.as_str(),
            "name": team.name,
            "sysids": numbers(&team.members),
        });
        let target = format!("/api/fleet/v1/teams/{}", team.id.as_str());
        let row = team.id.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute("DELETE FROM teams WHERE id = ?1", [row.as_str()])?;
                record_audit(tx, &actor, DELETE, &target, &audited)?;
                Ok::<_, StoreError>(())
            })
            .await?;
        self.inner.teams.send_modify(|teams| {
            Arc::make_mut(teams).remove(id);
        });
        Ok(team)
    }

    /// Writes `team` whole, taking its members out of any other team. `before` is who was in it.
    async fn save_team(
        &self,
        kind: EventKind,
        team: Team,
        before: &BTreeSet<Sysid>,
        actor: Actor,
    ) -> Result<Team, RegistryError> {
        let teams = self.teams();
        let moved: Vec<(Sysid, TeamId)> = team
            .members
            .iter()
            .filter_map(|sysid| {
                teams
                    .values()
                    .find(|other| other.id != team.id && other.members.contains(sysid))
                    .map(|other| (*sysid, other.id.clone()))
            })
            .collect();
        let touched: BTreeSet<Sysid> = before.union(&team.members).copied().collect();
        let audited = json!({
            "team": team.id.as_str(),
            "name": team.name,
            "color": team.color.as_str(),
            "members": numbers(&team.members),
            "sysids": numbers(&touched),
            "moved": moved
                .iter()
                .map(|(sysid, from)| json!({ "sysid": sysid.get(), "from": from.as_str() }))
                .collect::<Vec<_>>(),
        });
        let target = format!("/api/fleet/v1/teams/{}", team.id.as_str());
        let row = team.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO teams (id, name, color, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT (id) DO UPDATE SET name = excluded.name, \
                     color = excluded.color, updated_at = excluded.updated_at",
                    params![
                        row.id.as_str(),
                        row.name,
                        row.color.as_str(),
                        row.created_at,
                        row.updated_at,
                    ],
                )?;
                tx.execute(
                    "DELETE FROM team_members WHERE team_id = ?1",
                    [row.id.as_str()],
                )?;
                for sysid in &row.members {
                    tx.execute(
                        "INSERT INTO team_members (sysid, team_id) VALUES (?1, ?2) \
                         ON CONFLICT (sysid) DO UPDATE SET team_id = excluded.team_id",
                        params![sysid.get(), row.id.as_str()],
                    )?;
                }
                record_audit(tx, &actor, kind, &target, &audited)?;
                Ok::<_, StoreError>(())
            })
            .await?;
        let saved = team.clone();
        self.inner.teams.send_modify(|teams| {
            let teams = Arc::make_mut(teams);
            for (sysid, from) in &moved {
                if let Some(other) = teams.get_mut(from) {
                    other.members.remove(sysid);
                }
            }
            teams.insert(saved.id.clone(), saved);
        });
        Ok(team)
    }

    /// Takes `sysid` out of its team in memory, after a committed delete removed its row.
    pub(crate) fn commit_left_team(&self, sysid: Sysid) {
        self.inner.teams.send_if_modified(|teams| {
            let Some(id) = teams
                .values()
                .find(|team| team.members.contains(&sysid))
                .map(|team| team.id.clone())
            else {
                return false;
            };
            Arc::make_mut(teams)
                .get_mut(&id)
                .is_some_and(|team| team.members.remove(&sysid))
        });
    }
}

fn numbers(sysids: &BTreeSet<Sysid>) -> Vec<u8> {
    sysids.iter().map(|sysid| sysid.get()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Hardware, RegistryOrigin, RegistryVehicle, VehicleName};

    fn vehicles(sysids: &[u8]) -> RegisteredVehicles {
        Arc::new(
            sysids
                .iter()
                .map(|&n| {
                    let sysid = Sysid::new(n).unwrap();
                    let vehicle = RegistryVehicle {
                        sysid,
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
                    (sysid, vehicle)
                })
                .collect(),
        )
    }

    fn input(name: &str, members: &[u8]) -> TeamInput {
        TeamInput {
            name: name.to_owned(),
            color: VehicleColor::Red,
            members: members.to_vec(),
        }
    }

    #[test]
    fn members_must_be_registered_and_listed_once() {
        let registered = vehicles(&[1, 2, 3]);
        let none = Teams::default();
        let (name, members) =
            checked(&input("  알파 ", &[3, 1]), &registered, &none, None).unwrap();
        assert_eq!(name, "알파");
        assert_eq!(numbers(&members), [1, 3]);
        assert_eq!(
            checked(&input("a", &[1, 1]), &registered, &none, None),
            Err(RegistryError::DuplicateTeamMember(1))
        );
        assert_eq!(
            checked(&input("a", &[9, 0, 2, 9, 251]), &registered, &none, None),
            Err(RegistryError::TeamMemberNotRegistered(vec![0, 9, 251]))
        );
        for bad in ["", "   ", "a\u{7}b", &"가".repeat(101)] {
            assert_eq!(
                checked(&input(bad, &[]), &registered, &none, None),
                Err(RegistryError::InvalidTeamName),
                "{bad:?}"
            );
        }
    }
}
