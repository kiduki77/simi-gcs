//! The vehicle registry (spec FLT-05): the vehicles an admin registered, with the name and color
//! every screen shows for them, the design each is built to (FLT-16), and the payloads mounted
//! on them (FLT-13 to FLT-15). The database is the record; a copy of the vehicles in memory
//! follows each committed write, so the app stream and the link confirmations read names
//! without a query.
//!
//! Every audit row about one vehicle names it as `sysid` in its params, and a row about several
//! names them in `sysids`. That is how a vehicle's history finds its rows, whichever domain
//! wrote them.

mod design_link;
mod error;
mod mount;
mod payload;
mod payload_routes;
mod routes;
mod vehicle;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use design_api::{DesignId, VehicleDesignRef};
use ops_api::Sysid;
use serde_json::json;
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::{self, Row, params};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{Mutex, watch};

pub use design_link::{DesignImport, DesignInfo};
pub use error::RegistryError;
pub use mount::{
    AuditTime, MavComponent, Mount, MountChange, MountRequest, OfferedStation, Unmounted,
    VehicleMounts, mounted_at,
};
pub use payload::{
    MAX_SERIAL_CHARS, MountId, PayloadUnit, PayloadUnitId, PayloadUnitInput, Payloads,
};
pub use vehicle::{MAX_NOTES_CHARS, RegistryPatch, RegistryVehicle, VehicleColor, VehicleName};

pub const MIGRATIONS: simi_store::MigrationSet = simi_store::migrations!(
    "fleet_registry",
    [
        "0001_registry_vehicles",
        "0002_vehicle_designs",
        "0003_payloads"
    ]
);

const REGISTER: EventKind = EventKind::setting("fleet.registry.register");
const UPDATE: EventKind = EventKind::setting("fleet.registry.update");

/// Every registered vehicle by sysid.
pub type RegisteredVehicles = Arc<BTreeMap<Sysid, RegistryVehicle>>;

#[derive(Clone)]
pub struct Registry {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    vehicles: watch::Sender<RegisteredVehicles>,
    /// One write at a time, so the copy in memory takes the writes in commit order.
    writes: Mutex<()>,
}

const COLUMNS: &str = "sysid, name, color, visible, notes, registered_at, updated_at";
/// `COLUMNS` and the linked design's reference.
const VEHICLE_SELECT: &str = "SELECT v.sysid, v.name, v.color, v.visible, v.notes,      v.registered_at, v.updated_at, d.content_hash, d.design_id, d.revision      FROM registry_vehicles v LEFT JOIN vehicle_designs d ON d.content_hash = v.design_hash";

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
    let design = match row.get::<_, Option<String>>(7)? {
        None => None,
        Some(hash) => {
            let id: String = row.get(8)?;
            Some(VehicleDesignRef {
                content_hash: hash
                    .parse()
                    .map_err(|_| bad_column(7, format!("design hash {hash}")))?,
                id: DesignId::parse(&id).map_err(|_| bad_column(8, format!("design id {id}")))?,
                revision: row.get(9)?,
            })
        }
    };
    Ok(RegistryVehicle {
        sysid: Sysid::new(sysid).ok_or_else(|| bad_column(0, format!("sysid {sysid}")))?,
        name: VehicleName::parse(&name).map_err(|_| bad_column(1, format!("name {name:?}")))?,
        color: VehicleColor::parse(&color)
            .ok_or_else(|| bad_column(2, format!("color {color}")))?,
        visible: row.get(3)?,
        notes: row.get(4)?,
        registered_at: row.get(5)?,
        updated_at: row.get(6)?,
        design,
    })
}

impl Registry {
    /// `store` must have `MIGRATIONS` and `simi_http::MIGRATIONS` applied.
    pub async fn open(store: Store) -> Result<Registry, RegistryError> {
        let vehicles = store
            .read(|conn| {
                let mut statement = conn.prepare(VEHICLE_SELECT)?;
                let rows = statement
                    .query_map([], vehicle_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await?;
        let vehicles = vehicles
            .into_iter()
            .map(|vehicle| (vehicle.sysid, vehicle))
            .collect();
        Ok(Registry {
            inner: Arc::new(Inner {
                store,
                vehicles: watch::Sender::new(Arc::new(vehicles)),
                writes: Mutex::new(()),
            }),
        })
    }

    pub fn routes(&self) -> simi_http::Routes {
        routes::routes(self.clone())
    }

    /// The registered vehicles now, then after every committed change.
    pub fn subscribe(&self) -> watch::Receiver<RegisteredVehicles> {
        self.inner.vehicles.subscribe()
    }

    pub fn vehicles(&self) -> RegisteredVehicles {
        self.inner.vehicles.borrow().clone()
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
        let name = patch.name.as_deref().map(VehicleName::parse).transpose()?;
        if patch
            .notes
            .as_ref()
            .is_some_and(|notes| notes.chars().count() > MAX_NOTES_CHARS)
        {
            return Err(RegistryError::NotesTooLong);
        }
        let _write = self.inner.writes.lock().await;
        let registered = self.vehicles();
        if let Some(name) = &name {
            let taken = registered.values().any(|other| {
                other.sysid != sysid && other.name.as_str().eq_ignore_ascii_case(name.as_str())
            });
            if taken {
                return Err(RegistryError::NameTaken);
            }
        }
        let now = now_ms();
        let (vehicle, kind) = match registered.get(&sysid) {
            Some(current) => {
                let vehicle = RegistryVehicle {
                    sysid,
                    name: name.unwrap_or_else(|| current.name.clone()),
                    color: patch.color.unwrap_or(current.color),
                    visible: patch.visible.unwrap_or(current.visible),
                    notes: patch.notes.clone().unwrap_or_else(|| current.notes.clone()),
                    registered_at: current.registered_at,
                    updated_at: now,
                    design: current.design.clone(),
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
                    registered_at: now,
                    updated_at: now,
                    design: None,
                };
                (vehicle, REGISTER)
            }
        };
        let row = vehicle.clone();
        let audited = json!({
            "sysid": sysid.get(),
            "name": patch.name.as_ref().map(|_| row.name.as_str()),
            "color": patch.color.map(VehicleColor::as_str),
            "visible": patch.visible,
            "notes": patch.notes,
            "picked_color": (kind == REGISTER && patch.color.is_none()).then(|| row.color.as_str()),
        });
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    &format!(
                        "INSERT INTO registry_vehicles ({COLUMNS}) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                         ON CONFLICT (sysid) DO UPDATE SET name = excluded.name, \
                         color = excluded.color, visible = excluded.visible, \
                         notes = excluded.notes, updated_at = excluded.updated_at"
                    ),
                    params![
                        row.sysid.get(),
                        row.name.as_str(),
                        row.color.as_str(),
                        row.visible,
                        row.notes,
                        row.registered_at,
                        row.updated_at,
                    ],
                )?;
                let target = format!("/api/fleet/v1/vehicles/{}", row.sysid.get());
                record_audit(tx, &actor, kind, &target, &audited)?;
                Ok::<_, StoreError>(())
            })
            .await?;
        let stored = vehicle.clone();
        self.inner.vehicles.send_modify(|vehicles| {
            Arc::make_mut(vehicles).insert(sysid, stored);
        });
        Ok(vehicle)
    }
}
