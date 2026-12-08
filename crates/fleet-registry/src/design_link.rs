//! Vehicle designs (spec FLT-16). An admin imports the `.simidesign` file Studio exported and
//! links it to a registered vehicle. The registry keeps the file's bytes as imported, by
//! digest, and the vehicle keeps the reference, so the design a vehicle was linked with never
//! changes under it. Stations for mounting payloads come from the linked design.

use std::sync::Arc;

use design_api::{
    Airframe, ContentHash, DesignFile, DesignId, Station, VehicleDesignRef, read_design, verify,
};
use ops_api::Sysid;
use serde::Serialize;
use serde_json::json;
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::{self, OptionalExtension, params};
use simi_store::{Durability, StoreError};
use utoipa::ToSchema;

use crate::{Registry, RegistryError, RegistryVehicle, now_ms};

const IMPORT: EventKind = EventKind::setting("fleet.design.import");
const LINK: EventKind = EventKind::setting("fleet.registry.design");

/// What screens show of an imported design.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct DesignInfo {
    pub reference: VehicleDesignRef,
    pub name: String,
    pub airframe: Airframe,
    pub takeoff_mass_kg: f64,
    /// Where payloads mount on a vehicle linked to this design, in design order.
    pub stations: Vec<Station>,
    /// Unix milliseconds.
    pub imported_at: i64,
}

impl DesignInfo {
    pub(crate) fn of(file: &DesignFile, imported_at: i64) -> DesignInfo {
        let design = file.design();
        DesignInfo {
            reference: file.reference().clone(),
            name: design.name.clone(),
            airframe: design.airframe,
            takeoff_mass_kg: design.summary.takeoff_mass_kg,
            stations: design.stations.clone(),
            imported_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct DesignImport {
    pub design: DesignInfo,
    /// False when the registry already had this file, and nothing was written.
    pub created: bool,
}

enum Stored {
    Created,
    Existing { imported_at: i64 },
    RevisionTaken,
}

/// A stored row: the file and the reference it was stored under.
struct DesignRow {
    reference: VehicleDesignRef,
    file: Vec<u8>,
    imported_at: i64,
}

fn design_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DesignRow> {
    let hash: String = row.get(0)?;
    let id: String = row.get(1)?;
    let bad = |at: usize, what: String| crate::bad_column(at, what);
    Ok(DesignRow {
        reference: VehicleDesignRef {
            content_hash: hash
                .parse()
                .map_err(|_| bad(0, format!("content_hash {hash}")))?,
            id: DesignId::parse(&id).map_err(|_| bad(1, format!("design_id {id}")))?,
            revision: row.get(2)?,
        },
        file: row.get(3)?,
        imported_at: row.get(4)?,
    })
}

const DESIGN_COLUMNS: &str = "content_hash, design_id, revision, file, imported_at";

impl DesignRow {
    /// Reads the stored bytes again. A row whose bytes are not the design it names was
    /// changed outside the registry.
    fn open(self) -> Result<(DesignFile, i64), RegistryError> {
        match verify(&self.file, &self.reference) {
            Ok(file) => Ok((file, self.imported_at)),
            Err(error) => {
                tracing::error!(%error, hash = %self.reference.content_hash,
                    "stored vehicle design does not verify");
                Err(RegistryError::Storage)
            }
        }
    }
}

impl Registry {
    /// Checks and stores a design file. Importing a file the registry has is a no-op; another
    /// file for a design revision the registry has is refused.
    pub async fn import_design(
        &self,
        bytes: Vec<u8>,
        actor: Actor,
    ) -> Result<DesignImport, RegistryError> {
        // Hashing a file near the cap twice takes long enough to stall an async worker.
        let (file, bytes) =
            tokio::task::spawn_blocking(move || read_design(&bytes).map(|file| (file, bytes)))
                .await
                .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))?;
        let reference = file.reference().clone();
        let now = now_ms();
        let stored = {
            let reference = reference.clone();
            self.inner
                .store
                .write(Durability::Normal, move |tx| {
                    let hash = reference.content_hash.to_string();
                    let existing: Option<i64> = tx
                        .query_row(
                            "SELECT imported_at FROM vehicle_designs WHERE content_hash = ?1",
                            [&hash],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if let Some(imported_at) = existing {
                        return Ok::<_, StoreError>(Stored::Existing { imported_at });
                    }
                    let taken = tx
                        .query_row(
                            "SELECT 1 FROM vehicle_designs WHERE design_id = ?1 AND revision = ?2",
                            params![reference.id.as_str(), reference.revision],
                            |_| Ok(()),
                        )
                        .optional()?;
                    if taken.is_some() {
                        return Ok(Stored::RevisionTaken);
                    }
                    tx.execute(
                        &format!("INSERT INTO vehicle_designs ({DESIGN_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5)"),
                        params![hash, reference.id.as_str(), reference.revision, bytes, now],
                    )?;
                    let audited = json!({
                        "content_hash": hash,
                        "design_id": reference.id.as_str(),
                        "revision": reference.revision,
                        "bytes": bytes.len(),
                    });
                    record_audit(tx, &actor, IMPORT, "/api/fleet/v1/designs", &audited)?;
                    Ok(Stored::Created)
                })
                .await?
        };
        match stored {
            Stored::Created => Ok(DesignImport {
                design: DesignInfo::of(&file, now),
                created: true,
            }),
            Stored::Existing { imported_at } => Ok(DesignImport {
                design: DesignInfo::of(&file, imported_at),
                created: false,
            }),
            Stored::RevisionTaken => Err(RegistryError::DesignRevisionConflict {
                design: reference.id,
                revision: reference.revision,
            }),
        }
    }

    /// Every imported design, by design id and revision.
    pub async fn designs(&self) -> Result<Vec<DesignInfo>, RegistryError> {
        let rows = self
            .inner
            .store
            .read(|conn| {
                let mut statement = conn.prepare(&format!(
                    "SELECT {DESIGN_COLUMNS} FROM vehicle_designs ORDER BY design_id, revision"
                ))?;
                let rows = statement
                    .query_map([], design_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await?;
        rows.into_iter()
            .map(|row| row.open().map(|(file, at)| DesignInfo::of(&file, at)))
            .collect()
    }

    pub(crate) async fn stored_design(
        &self,
        hash: ContentHash,
    ) -> Result<Option<(DesignFile, i64)>, RegistryError> {
        let row = self
            .inner
            .store
            .read(move |conn| {
                conn.query_row(
                    &format!(
                        "SELECT {DESIGN_COLUMNS} FROM vehicle_designs WHERE content_hash = ?1"
                    ),
                    [hash.to_string()],
                    design_row,
                )
                .optional()
                .map_err(StoreError::from)
            })
            .await?;
        row.map(DesignRow::open).transpose()
    }

    /// The design linked to `sysid`, as imported, with when it was imported. `None` when the
    /// vehicle has no design.
    pub async fn design_of(
        &self,
        sysid: Sysid,
    ) -> Result<Option<(DesignFile, i64)>, RegistryError> {
        let vehicle = self
            .vehicles()
            .get(&sysid)
            .cloned()
            .ok_or(RegistryError::VehicleNotRegistered)?;
        match vehicle.design {
            None => Ok(None),
            Some(reference) => match self.stored_design(reference.content_hash).await? {
                Some(found) => Ok(Some(found)),
                None => {
                    tracing::error!(sysid = sysid.get(), "linked vehicle design row is missing");
                    Err(RegistryError::Storage)
                }
            },
        }
    }

    /// Links the imported design with digest `hash` to `sysid`, or unlinks with `None`, and
    /// audits the change in the same transaction.
    pub async fn link_design(
        &self,
        sysid: Sysid,
        hash: Option<ContentHash>,
        actor: Actor,
    ) -> Result<RegistryVehicle, RegistryError> {
        let reference = match hash {
            None => None,
            Some(hash) => {
                let (file, _) = self
                    .stored_design(hash)
                    .await?
                    .ok_or(RegistryError::DesignNotFound)?;
                Some(file.reference().clone())
            }
        };
        let _write = self.inner.writes.lock().await;
        let current = self
            .vehicles()
            .get(&sysid)
            .cloned()
            .ok_or(RegistryError::VehicleNotRegistered)?;
        let vehicle = RegistryVehicle {
            design: reference.clone(),
            updated_at: now_ms(),
            ..current
        };
        let row = vehicle.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let hash = reference.as_ref().map(|r| r.content_hash.to_string());
                tx.execute(
                    "UPDATE registry_vehicles SET design_hash = ?1, updated_at = ?2 WHERE sysid = ?3",
                    params![hash, row.updated_at, row.sysid.get()],
                )?;
                let audited = json!({
                    "sysid": row.sysid.get(),
                    "content_hash": hash,
                    "design_id": reference.as_ref().map(|r| r.id.as_str()),
                    "revision": reference.as_ref().map(|r| r.revision),
                });
                let target = format!("/api/fleet/v1/vehicles/{}/design", row.sysid.get());
                record_audit(tx, &actor, LINK, &target, &audited)?;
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
