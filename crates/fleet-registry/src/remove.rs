//! Unpairing a companion device (spec FLT-04) and deleting a vehicle from the registry (FLT-06).
//! Each runs appendix B's guard (`Unpair`, `RegistryDelete`) inside its one transaction, right
//! before the first write. An armed vehicle, and a live one last seen disarmed too long ago, are
//! refused and nothing changes. A vehicle with no live link or never seen may be powered off,
//! sold or scrapped, so the admin may still remove it by typing its name: the first call answers
//! `confirm_required`, and the same call with `confirm` set to the name goes through, audited
//! with why it needed one. The retry is judged again, so a vehicle that armed in between is
//! refused. Telling the drone's agent comes after the commit: the agent cannot take part in the
//! transaction, and a refused or failed change must never reach the drone.
//!
//! What a delete does with each thing kept about the vehicle:
//! - Its registry row goes, and with it the design link. Design files stay, as every import does.
//! - It leaves its team, so a later vehicle under the same sysid starts in no team. The team
//!   stays, and the delete's audit row names it.
//! - Its paired device is released: the row stays with its last sysid (issue #435), so the same
//!   board gets its number back. A pending claim of that device is dropped.
//! - Open mounts close at the delete's audit time. Closed mounts and the payload units stay, so
//!   the mount history of any past moment reads as it was.
//! - Its site (`vehicle_sites`, owned by `fleet-config`) goes through [`ReleaseSite`], so a later
//!   vehicle under the same sysid starts at no site.
//! - Audit rows are never changed. A vehicle's history shows the rows since the last delete of
//!   its sysid; the delete's own row closes the old vehicle's history.
//! - Records about what the flight controller heard as this sysid stay: the onboard fence record,
//!   fences that name the sysid, recorded events and the message log. They describe the aircraft
//!   on the link, which flies whether or not it is registered.
//! - No link has origin `registry` yet, and a saved link names no sysid, so no link goes. The unit
//!   that saves registry links removes them here.
//!
//! An unpair releases the device alone. The vehicle stays registered, with its mounts and site.

use std::sync::Arc;

use ops_api::{
    ArmedGuard, BlockReason, Confirmation, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet,
};
use serde::Serialize;
use serde_json::{Value, json};
use simi_http::{Actor, BoxFuture, EventKind, record_audit};
use simi_store::rusqlite::{self, OptionalExtension, Transaction, params};
use simi_store::{Durability, StoreError};
use utoipa::ToSchema;

use crate::enroll::is_device_id;
use crate::mount::{AuditRow, audit, close, open_mounts};
use crate::payload::Written;
use crate::{
    Device, Mount, Registry, RegistryError, RegistryOrigin, RegistryVehicle, TeamId, now_ms,
};

const UNPAIR: EventKind = EventKind::setting("fleet.device.unpair");
/// The audit kind of a registry delete. A vehicle's history starts after the newest such row
/// for its sysid.
pub const VEHICLE_DELETE: EventKind = EventKind::setting("fleet.registry.delete");

/// What became of telling a drone's agent to forget this GCS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentNotice {
    /// The paired device answered, under its signature, that it no longer pairs with this GCS.
    Forgotten,
    /// No answer in time. The drone still names this GCS until `dxsky unpair` runs on it or the
    /// unpair is sent again while it is reachable.
    Unreachable,
    /// Something answered, but not a signed confirmation from the paired device.
    NotConfirmed,
}

/// The drones, as unpairing reaches them. The assembly answers through `fleet-agent`.
pub trait DeviceUnpairing: Send + Sync + 'static {
    /// Tells the agent of `device` to forget this GCS. Answers within a bounded time.
    fn unpair<'a>(&'a self, device: &'a Device) -> BoxFuture<'a, AgentNotice>;
}

/// Takes a vehicle off its site inside the delete's transaction, and answers the site's id.
pub type ReleaseSite =
    Arc<dyn Fn(&Transaction<'_>, Sysid) -> rusqlite::Result<Option<String>> + Send + Sync>;

/// What unpairing and deleting need besides the registry.
#[derive(Clone)]
pub struct Removal {
    pub guard: ArmedGuard,
    pub agents: Arc<dyn DeviceUnpairing>,
    pub release_site: ReleaseSite,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Unpaired {
    /// The device as it is now: released.
    pub device: Device,
    /// False when the device was released already. Then only its agent was told again.
    pub released_now: bool,
    pub agent: AgentNotice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VehicleDeleted {
    /// The vehicle as it was registered.
    pub vehicle: RegistryVehicle,
    /// The device released with it, as it is now.
    pub device: Option<Device>,
    /// The mounts the delete ended, by station.
    pub closed_mounts: Vec<Mount>,
    /// The site the vehicle was taken off.
    pub site_profile: Option<String>,
    /// The team the vehicle left.
    pub team: Option<TeamId>,
    /// Null when no device was paired.
    pub agent: Option<AgentNotice>,
    /// The delete's audit row. `GET /vehicles/{sysid}/history?deletion=` with it reads this
    /// vehicle's history after its sysid is registered again.
    pub deletion: i64,
}

/// Appendix B's verdict on removing `sysid` now: clear, confirmed by name, or refused.
fn judge(
    guard: &ArmedGuard,
    site: GuardSite,
    sysid: Sysid,
    vehicle_name: String,
    confirm: Option<&str>,
) -> Result<Option<Confirmation>, RegistryError> {
    let blockers = match guard.check(site, &GuardScope::Vehicles(SysidSet::one(sysid))) {
        GuardDecision::Clear => return Ok(None),
        GuardDecision::Blocked(blockers) => blockers,
    };
    let unseen = |reason| matches!(reason, BlockReason::LinkLost | BlockReason::ArmedUnknown);
    match blockers.first() {
        Some(blocker) if blockers.iter().all(|b| unseen(b.reason)) => Confirmation {
            vehicle_name,
            reason: blocker.reason,
        }
        .given(confirm)
        .map(Some)
        .map_err(RegistryError::ConfirmRequired),
        _ => Err(RegistryError::MaintenanceBlocked(blockers)),
    }
}

/// The confirmation, if any, in an audit row, with the keys every confirmed guard site uses.
fn confirmation(audited: &mut Value, site: &str, confirmed: Option<&Confirmation>) {
    audited["confirmed"] = confirmed.is_some().into();
    if let Some(confirmed) = confirmed {
        audited["guard_site"] = site.into();
        audited["vehicle_name"] = confirmed.vehicle_name.as_str().into();
        audited["reason"] = confirmed.reason.as_str().into();
    }
}

fn release_device(tx: &Transaction<'_>, device_id: &str, at: i64) -> rusqlite::Result<usize> {
    tx.execute(
        "UPDATE devices SET released_at = ?2 WHERE device_id = ?1 AND released_at IS NULL",
        params![device_id, at],
    )
}

impl Registry {
    /// Releases `device_id` from its sysid, audited in the same transaction, then tells its
    /// agent. A released device changes nothing and its agent is told again, so sending this
    /// once the drone is reachable finishes an unpair that could not reach it. `confirm` is the
    /// name a `confirm_required` answer asked for.
    pub async fn unpair(
        &self,
        device_id: &str,
        confirm: Option<String>,
        removal: &Removal,
        actor: Actor,
    ) -> Result<Unpaired, RegistryError> {
        if !is_device_id(device_id) {
            return Err(RegistryError::DeviceNotFound);
        }
        let write = self.inner.writes.lock().await;
        let device = self
            .devices()
            .get(device_id)
            .cloned()
            .ok_or(RegistryError::DeviceNotFound)?;
        if device.sim {
            return Err(RegistryError::SimVehicleUseDetach {
                sysid: device.sysid.get(),
            });
        }
        let released_now = device.released_at.is_none();
        let now = now_ms();
        let (guard, id, sysid) = (
            removal.guard.clone(),
            device.device_id.clone(),
            device.sysid,
        );
        let vehicle_name = self.name_of(sysid);
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let confirmed = match judge(
                    &guard,
                    GuardSite::Unpair,
                    sysid,
                    vehicle_name,
                    confirm.as_deref(),
                ) {
                    Ok(confirmed) => confirmed,
                    Err(refused) => return Ok(Written::Refused(refused)),
                };
                release_device(tx, &id, now)?;
                let target = format!("/api/fleet/v1/devices/{id}/pairing");
                let mut audited = json!({
                    "device_id": id,
                    "sysid": sysid.get(),
                    "released_now": released_now,
                });
                confirmation(&mut audited, "unpair", confirmed.as_ref());
                record_audit(tx, &actor, UNPAIR, &target, &audited)?;
                Ok::<_, StoreError>(Written::Done(()))
            })
            .await?
            .into_result()?;
        let device = Device {
            released_at: device.released_at.or(Some(now)),
            ..device
        };
        self.commit_released(&device);
        drop(write);
        let agent = removal.agents.unpair(&device).await;
        Ok(Unpaired {
            device,
            released_now,
            agent,
        })
    }

    /// Deletes `sysid` from the registry with everything the module doc lists, in one
    /// transaction with its audit row, then tells the released device's agent. `confirm` is the
    /// name a `confirm_required` answer asked for.
    pub async fn delete_vehicle(
        &self,
        sysid: Sysid,
        confirm: Option<String>,
        removal: &Removal,
        actor: Actor,
    ) -> Result<VehicleDeleted, RegistryError> {
        let write = self.inner.writes.lock().await;
        let vehicle = self
            .vehicles()
            .get(&sysid)
            .cloned()
            .ok_or(RegistryError::VehicleNotRegistered)?;
        let device = self.paired_device(sysid);
        if vehicle.origin != RegistryOrigin::Real || device.as_ref().is_some_and(|d| d.sim) {
            return Err(RegistryError::SimVehicleUseDetach { sysid: sysid.get() });
        }
        let now = now_ms();
        let guard = removal.guard.clone();
        let release_site = Arc::clone(&removal.release_site);
        let (name, device_id) = (
            vehicle.name.as_str().to_owned(),
            device.as_ref().map(|device| device.device_id.clone()),
        );
        let (closed_mounts, site_profile, deletion, team) = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let confirmed = match judge(
                    &guard,
                    GuardSite::RegistryDelete,
                    sysid,
                    name.clone(),
                    confirm.as_deref(),
                ) {
                    Ok(confirmed) => confirmed,
                    Err(refused) => return Ok(Written::Refused(refused)),
                };
                if let Some(id) = &device_id {
                    release_device(tx, id, now)?;
                }
                let left: Option<String> = tx
                    .query_row(
                        "DELETE FROM team_members WHERE sysid = ?1 RETURNING team_id",
                        [sysid.get()],
                        |row| row.get(0),
                    )
                    .optional()?;
                tx.execute(
                    "DELETE FROM registry_vehicles WHERE sysid = ?1",
                    [sysid.get()],
                )?;
                let site = release_site(tx, sysid)?;
                let open = open_mounts(tx, sysid)?;
                let target = format!("/api/fleet/v1/vehicles/{}", sysid.get());
                let mut audited = json!({
                    "sysid": sysid.get(),
                    "name": name,
                    "device_id": device_id,
                    "mounts": open.iter().map(|mount| mount.id.as_str()).collect::<Vec<_>>(),
                    "site_profile": site,
                    "team": left,
                });
                confirmation(&mut audited, "registry_delete", confirmed.as_ref());
                let AuditRow { id, at, by } = audit(tx, &actor, VEHICLE_DELETE, &target, &audited)?;
                let closed = open
                    .iter()
                    .map(|mount| close(tx, &mount.id, &at, &by))
                    .collect::<Result<Vec<_>, _>>()?;
                let team = left.as_deref().and_then(TeamId::parse);
                Ok::<_, StoreError>(Written::Done((closed, site, id, team)))
            })
            .await?
            .into_result()?;
        let device = device.map(|device| Device {
            released_at: Some(now),
            ..device
        });
        if let Some(device) = &device {
            self.commit_released(device);
        }
        self.commit_left_team(sysid);
        self.inner.vehicles.send_modify(|vehicles| {
            Arc::make_mut(vehicles).remove(&sysid);
        });
        drop(write);
        let agent = match &device {
            Some(device) => Some(removal.agents.unpair(device).await),
            None => None,
        };
        Ok(VehicleDeleted {
            vehicle,
            device,
            closed_mounts,
            site_profile,
            team,
            agent,
            deletion,
        })
    }

    fn commit_released(&self, device: &Device) {
        self.inner
            .pending
            .lock()
            .expect("pending lock")
            .remove(&device.device_id);
        let stored = device.clone();
        self.inner.devices.send_modify(|devices| {
            Arc::make_mut(devices).insert(stored.device_id.clone(), stored);
        });
    }
}
