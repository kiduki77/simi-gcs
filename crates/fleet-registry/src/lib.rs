//! The vehicle registry (spec FLT-05) and the companion devices paired to it (FLT-03): the
//! vehicles an admin registered, with the name and color every screen shows for them, the
//! design each is built to (FLT-16), which device flies as which sysid, and the payloads
//! mounted on them (FLT-13 to FLT-15). The database is the record; a copy in memory follows
//! each committed write, so the app stream and the link confirmations read names without a
//! query.
//!
//! Teams are in `teams.rs`, and the fleet's readiness by team (FLT-10) in `readiness.rs`.
//!
//! Unpairing and deleting, and what a delete does with each thing kept about a vehicle, are in
//! `remove.rs`.
//!
//! Every audit row about one vehicle names it as `sysid` in its params, and a row about several
//! names them in `sysids`. That is how a vehicle's history finds its rows, whichever domain
//! wrote them.

mod design_link;
mod enroll;
mod error;
mod mount;
mod payload;
mod payload_routes;
pub mod readiness;
mod remove;
mod routes;
mod sim;
mod teams;
mod vehicle;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use design_api::{DesignId, VehicleDesignRef};
use ops_api::Sysid;
use ops_api::readiness::ReadinessBook;
use serde_json::json;
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::{self, Row, Transaction, params};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{Mutex, watch};

pub use design_link::{DesignImport, DesignInfo};
pub use enroll::{
    ClaimedDevice, Device, DevicePairing, EnrollRequest, Enrollment, KeyChange, PENDING_TTL,
};
pub use error::{ConflictField, RegistryError};
pub use mount::{
    AuditTime, MavComponent, Mount, MountChange, MountRequest, OfferedStation, Unmounted,
    VehicleMounts, mounted_at,
};
pub use payload::{
    MAX_SERIAL_CHARS, MountId, PayloadUnit, PayloadUnitId, PayloadUnitInput, Payloads,
};
pub use remove::{
    AgentNotice, DeviceUnpairing, ReleaseSite, Removal, Unpaired, VEHICLE_DELETE, VehicleDeleted,
};
pub use teams::{MAX_TEAM_NAME_CHARS, Team, TeamId, TeamInput, Teams};
pub use vehicle::{
    AirframeKind, Hardware, LinkTransport, MAX_HARDWARE_TEXT_CHARS, MAX_NOTES_CHARS,
    RegistryOrigin, RegistryPatch, RegistryVehicle, Tristate, VehicleColor, VehicleName,
};

pub const MIGRATIONS: simi_store::MigrationSet = simi_store::migrations!(
    "fleet_registry",
    [
        "0001_registry_vehicles",
        "0002_vehicle_designs",
        "0003_devices",
        "0004_payloads",
        "0005_vehicle_origin",
        "0006_teams"
    ]
);

const REGISTER: EventKind = EventKind::setting("fleet.registry.register");
const UPDATE: EventKind = EventKind::setting("fleet.registry.update");
const HIDE_CANDIDATE: EventKind = EventKind::setting("fleet.candidates.hide");

/// Every registered vehicle by sysid.
pub type RegisteredVehicles = Arc<BTreeMap<Sysid, RegistryVehicle>>;
/// Every device this GCS ever paired, released ones included, by device id.
pub type Devices = Arc<BTreeMap<String, Device>>;
/// The device ids of the enrollment candidates an admin hid.
pub type HiddenCandidates = Arc<BTreeSet<String>>;

#[derive(Clone)]
pub struct Registry {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    vehicles: watch::Sender<RegisteredVehicles>,
    devices: watch::Sender<Devices>,
    hidden: watch::Sender<HiddenCandidates>,
    teams: watch::Sender<Teams>,
    /// One write at a time, so the copies in memory take the writes in commit order.
    writes: Mutex<()>,
    /// Claims the drone accepted whose enrollment did not commit, by device id. The claim cannot be
    /// undone, so the same request sent again finishes the enrollment with it.
    pending: SyncMutex<BTreeMap<String, enroll::Pending>>,
}

const COLUMNS: &str = "sysid, name, color, visible, notes, hardware, registered_at, updated_at, sim_studio, sim_run_id";
/// `COLUMNS` and the linked design's reference.
const VEHICLE_SELECT: &str = "SELECT v.sysid, v.name, v.color, v.visible, v.notes, v.hardware,      v.registered_at, v.updated_at, d.content_hash, d.design_id, d.revision, v.sim_studio,      v.sim_run_id FROM registry_vehicles v LEFT JOIN vehicle_designs d ON d.content_hash = v.design_hash";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn bad_column(at: usize, message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, message.into())
}

fn vehicle_row(row: &Row<'_>) -> rusqlite::Result<RegistryVehicle> {
    let sysid: u8 = row.get(0)?;
    let name: String = row.get(1)?;
    let color: String = row.get(2)?;
    let hardware: String = row.get(5)?;
    let design = match row.get::<_, Option<String>>(8)? {
        None => None,
        Some(hash) => {
            let id: String = row.get(9)?;
            Some(VehicleDesignRef {
                content_hash: hash
                    .parse()
                    .map_err(|_| bad_column(8, format!("design hash {hash}")))?,
                id: DesignId::parse(&id).map_err(|_| bad_column(9, format!("design id {id}")))?,
                revision: row.get(10)?,
            })
        }
    };
    let origin = match (row.get::<_, Option<String>>(11)?, row.get(12)?) {
        (None, None) => RegistryOrigin::Real,
        (Some(studio), Some(run_id)) => RegistryOrigin::Sim { studio, run_id },
        _ => return Err(bad_column(11, "half a sim origin".to_owned())),
    };
    Ok(RegistryVehicle {
        sysid: Sysid::new(sysid).ok_or_else(|| bad_column(0, format!("sysid {sysid}")))?,
        name: VehicleName::parse(&name).map_err(|_| bad_column(1, format!("name {name:?}")))?,
        color: VehicleColor::parse(&color)
            .ok_or_else(|| bad_column(2, format!("color {color}")))?,
        visible: row.get(3)?,
        notes: row.get(4)?,
        hardware: serde_json::from_str(&hardware)
            .map_err(|error| bad_column(5, format!("hardware: {error}")))?,
        registered_at: row.get(6)?,
        updated_at: row.get(7)?,
        design,
        origin,
    })
}

fn write_vehicle(tx: &Transaction<'_>, row: &RegistryVehicle) -> rusqlite::Result<()> {
    let hardware = serde_json::to_string(&row.hardware).expect("hardware serializes");
    let (sim_studio, sim_run_id) = match &row.origin {
        RegistryOrigin::Real => (None, None),
        RegistryOrigin::Sim { studio, run_id } => (Some(studio.as_str()), Some(run_id.as_str())),
    };
    tx.execute(
        &format!(
            "INSERT INTO registry_vehicles ({COLUMNS}) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT (sysid) DO UPDATE SET name = excluded.name, \
             color = excluded.color, visible = excluded.visible, \
             notes = excluded.notes, hardware = excluded.hardware, \
             updated_at = excluded.updated_at, sim_studio = excluded.sim_studio, \
             sim_run_id = excluded.sim_run_id"
        ),
        params![
            row.sysid.get(),
            row.name.as_str(),
            row.color.as_str(),
            row.visible,
            row.notes,
            hardware,
            row.registered_at,
            row.updated_at,
            sim_studio,
            sim_run_id,
        ],
    )?;
    Ok(())
}

/// The vehicle `patch` makes of `sysid` among `registered`, and whether it registers it.
fn patched(
    registered: &RegisteredVehicles,
    sysid: Sysid,
    patch: &RegistryPatch,
    now: i64,
) -> Result<(RegistryVehicle, EventKind), RegistryError> {
    let name = patch.name.as_deref().map(VehicleName::parse).transpose()?;
    if patch
        .notes
        .as_ref()
        .is_some_and(|notes| notes.chars().count() > MAX_NOTES_CHARS)
    {
        return Err(RegistryError::NotesTooLong);
    }
    let hardware = patch
        .hardware
        .clone()
        .map(Hardware::normalized)
        .transpose()?;
    if let Some(name) = &name {
        let taken = registered.values().any(|other| {
            other.sysid != sysid && other.name.as_str().eq_ignore_ascii_case(name.as_str())
        });
        if taken {
            return Err(RegistryError::NameTaken);
        }
    }
    Ok(match registered.get(&sysid) {
        Some(current) => {
            let vehicle = RegistryVehicle {
                sysid,
                name: name.unwrap_or_else(|| current.name.clone()),
                color: patch.color.unwrap_or(current.color),
                visible: patch.visible.unwrap_or(current.visible),
                notes: patch.notes.clone().unwrap_or_else(|| current.notes.clone()),
                hardware: hardware.unwrap_or_else(|| current.hardware.clone()),
                registered_at: current.registered_at,
                updated_at: now,
                design: current.design.clone(),
                origin: current.origin.clone(),
            };
            (vehicle, UPDATE)
        }
        None => {
            let vehicle = RegistryVehicle {
                sysid,
                name: name.ok_or(RegistryError::NameRequired)?,
                color: patch.color.unwrap_or_else(|| {
                    VehicleColor::first_free(registered.values().map(|other| other.color))
                }),
                visible: patch.visible.unwrap_or(true),
                notes: patch.notes.clone().unwrap_or_default(),
                hardware: hardware.unwrap_or_default(),
                registered_at: now,
                updated_at: now,
                design: None,
                origin: RegistryOrigin::Real,
            };
            (vehicle, REGISTER)
        }
    })
}

impl Registry {
    /// `store` must have `MIGRATIONS` and `simi_http::MIGRATIONS` applied.
    pub async fn open(store: Store) -> Result<Registry, RegistryError> {
        let (vehicles, devices, hidden, teams) = store
            .read(|conn| {
                let mut statement = conn.prepare(VEHICLE_SELECT)?;
                let vehicles = statement
                    .query_map([], vehicle_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let devices = enroll::load_devices(conn)?;
                let mut statement = conn.prepare("SELECT device_id FROM hidden_candidates")?;
                let hidden = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<BTreeSet<_>>>()?;
                let teams = teams::load_teams(conn)?;
                Ok::<_, StoreError>((vehicles, devices, hidden, teams))
            })
            .await?;
        let vehicles = vehicles
            .into_iter()
            .map(|vehicle| (vehicle.sysid, vehicle))
            .collect();
        let devices = devices
            .into_iter()
            .map(|device| (device.device_id.clone(), device))
            .collect();
        Ok(Registry {
            inner: Arc::new(Inner {
                store,
                vehicles: watch::Sender::new(Arc::new(vehicles)),
                devices: watch::Sender::new(Arc::new(devices)),
                hidden: watch::Sender::new(Arc::new(hidden)),
                teams: watch::Sender::new(Arc::new(teams)),
                writes: Mutex::new(()),
                pending: SyncMutex::new(BTreeMap::new()),
            }),
        })
    }

    /// The vehicle and candidate routes, for `/api/fleet/v1`.
    pub fn routes(&self) -> simi_http::Routes {
        routes::routes(self.clone())
    }

    /// `GET /readiness`, for `/api/fleet/v1`. `readiness` is each vehicle's, from `ops-vehicle`.
    pub fn readiness_routes(&self, readiness: watch::Receiver<ReadinessBook>) -> simi_http::Routes {
        routes::readiness_routes(self.clone(), readiness)
    }

    /// `POST /enrollments`, for `/api/fleet/v1`. `pairing` reaches the drones.
    pub fn enrollment_routes(&self, pairing: Arc<dyn DevicePairing>) -> simi_http::Routes {
        routes::enrollment_routes(self.clone(), pairing)
    }

    /// `DELETE /devices/{id}/pairing` and `DELETE /vehicles/{sysid}`, for `/api/fleet/v1`.
    pub fn removal_routes(&self, removal: Removal) -> simi_http::Routes {
        routes::removal_routes(self.clone(), removal)
    }

    /// The registered vehicles now, then after every committed change.
    pub fn subscribe(&self) -> watch::Receiver<RegisteredVehicles> {
        self.inner.vehicles.subscribe()
    }

    pub fn vehicles(&self) -> RegisteredVehicles {
        self.inner.vehicles.borrow().clone()
    }

    /// The paired devices now, then after every committed change.
    pub fn subscribe_devices(&self) -> watch::Receiver<Devices> {
        self.inner.devices.subscribe()
    }

    pub fn devices(&self) -> Devices {
        self.inner.devices.borrow().clone()
    }

    /// The device paired for `sysid` now. A released device is paired to nothing.
    pub fn paired_device(&self, sysid: Sysid) -> Option<Device> {
        self.inner
            .devices
            .borrow()
            .values()
            .find(|device| device.released_at.is_none() && device.sysid == sysid)
            .cloned()
    }

    /// The hidden candidates now, then after every committed change.
    pub fn subscribe_hidden_candidates(&self) -> watch::Receiver<HiddenCandidates> {
        self.inner.hidden.subscribe()
    }

    /// What screens and confirmations call `sysid`: its registered name, or its number when it
    /// is not registered.
    pub fn name_of(&self, sysid: Sysid) -> String {
        self.inner.vehicles.borrow().get(&sysid).map_or_else(
            || sysid.get().to_string(),
            |vehicle| vehicle.name.as_str().to_owned(),
        )
    }

    /// Applies `patch` to `sysid`, registering it when it has no row, and audits the change in
    /// the same transaction.
    pub async fn patch(
        &self,
        sysid: Sysid,
        patch: RegistryPatch,
        actor: Actor,
    ) -> Result<RegistryVehicle, RegistryError> {
        let _write = self.inner.writes.lock().await;
        let (vehicle, kind) = patched(&self.vehicles(), sysid, &patch, now_ms())?;
        let row = vehicle.clone();
        let audited = json!({
            "sysid": sysid.get(),
            "name": patch.name.as_ref().map(|_| row.name.as_str()),
            "color": patch.color.map(VehicleColor::as_str),
            "visible": patch.visible,
            "notes": patch.notes,
            "hardware": patch.hardware.as_ref().map(|_| &row.hardware),
            "picked_color": (kind == REGISTER && patch.color.is_none()).then(|| row.color.as_str()),
        });
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                write_vehicle(tx, &row)?;
                let target = format!("/api/fleet/v1/vehicles/{}", row.sysid.get());
                record_audit(tx, &actor, kind, &target, &audited)?;
                Ok::<_, StoreError>(())
            })
            .await?;
        self.commit_vehicle(vehicle.clone());
        Ok(vehicle)
    }

    /// Hides or shows an enrollment candidate, audited in the same transaction.
    pub async fn set_candidate_hidden(
        &self,
        device_id: &str,
        hidden: bool,
        actor: Actor,
    ) -> Result<(), RegistryError> {
        let device_id =
            &enroll::canonical_device_id(device_id).ok_or(RegistryError::InvalidDeviceId)?;
        let _write = self.inner.writes.lock().await;
        let device = device_id.clone();
        let now = now_ms();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                if hidden {
                    tx.execute(
                        "INSERT INTO hidden_candidates (device_id, hidden_at) VALUES (?1, ?2) \
                         ON CONFLICT (device_id) DO NOTHING",
                        params![device, now],
                    )?;
                } else {
                    tx.execute(
                        "DELETE FROM hidden_candidates WHERE device_id = ?1",
                        params![device],
                    )?;
                }
                let target = format!("/api/fleet/v1/candidates/{device}/hidden");
                record_audit(
                    tx,
                    &actor,
                    HIDE_CANDIDATE,
                    &target,
                    &json!({ "hidden": hidden }),
                )?;
                Ok::<_, StoreError>(())
            })
            .await?;
        self.inner.hidden.send_modify(|set| {
            let set = Arc::make_mut(set);
            if hidden {
                set.insert(device_id.to_owned());
            } else {
                set.remove(device_id);
            }
        });
        Ok(())
    }

    fn commit_vehicle(&self, vehicle: RegistryVehicle) {
        self.inner.vehicles.send_modify(|vehicles| {
            Arc::make_mut(vehicles).insert(vehicle.sysid, vehicle);
        });
    }
}

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![simi_http::situations_of::<crate::error::RegistryError>()]
}
