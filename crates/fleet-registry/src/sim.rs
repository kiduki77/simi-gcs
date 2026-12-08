//! Sim vehicles a Studio attaches (spec FLT-07). A sim companion enrolls like a drone's, as a
//! sysid and device new to this GCS, and its vehicle is registered hidden until the attachment
//! shows it. A sim row lives only while the attachment does: detaching forgets the row and its
//! device, and so does a GCS that starts, since no Studio is attached then.

use std::sync::Arc;

use design_api::VehicleDesignRef;
use ops_api::Sysid;
use simi_http::Actor;
use simi_store::rusqlite::params;
use simi_store::{Durability, StoreError};

use crate::{DevicePairing, EnrollRequest, Enrollment, Registry, RegistryError, RegistryOrigin};

impl Registry {
    /// Enrolls a sim companion as `request.sysid`, which it must name, and registers its vehicle
    /// hidden with `origin`, audited in the same transaction. Refused when the sysid has a
    /// registry row or the device was ever paired here.
    pub async fn enroll_sim(
        &self,
        request: EnrollRequest,
        studio: String,
        run_id: String,
        pairing: &dyn DevicePairing,
        actor: Actor,
    ) -> Result<Enrollment, RegistryError> {
        let origin = RegistryOrigin::Sim { studio, run_id };
        self.enroll_as(request, origin, pairing, actor).await
    }

    /// Shows the sim vehicle at `sysid` and links `design` to it when this GCS imported exactly
    /// that design. Returns whether the design is linked.
    pub async fn show_sim(
        &self,
        sysid: Sysid,
        design: &VehicleDesignRef,
    ) -> Result<bool, RegistryError> {
        let imported = self
            .stored_design(design.content_hash)
            .await?
            .is_some_and(|(file, _)| file.reference() == design);
        let _write = self.inner.writes.lock().await;
        let mut vehicle = self
            .vehicles()
            .get(&sysid)
            .filter(|vehicle| matches!(vehicle.origin, RegistryOrigin::Sim { .. }))
            .cloned()
            .ok_or(RegistryError::VehicleNotRegistered)?;
        vehicle.visible = true;
        vehicle.design = imported.then(|| design.clone());
        vehicle.updated_at = crate::now_ms();
        let row = vehicle.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let hash = row.design.as_ref().map(|r| r.content_hash.to_string());
                tx.execute(
                    "UPDATE registry_vehicles SET visible = 1, design_hash = ?1, updated_at = ?2 \
                     WHERE sysid = ?3 AND sim_studio IS NOT NULL",
                    params![hash, row.updated_at, row.sysid.get()],
                )?;
                Ok::<_, StoreError>(())
            })
            .await?;
        self.commit_vehicle(vehicle);
        Ok(imported)
    }

    /// Forgets the sim vehicle at `sysid` and the device paired to it. A real vehicle is never
    /// forgotten. False when there was no sim vehicle there.
    pub async fn forget_sim(&self, sysid: Sysid) -> Result<bool, RegistryError> {
        let _write = self.inner.writes.lock().await;
        let is_sim = self
            .vehicles()
            .get(&sysid)
            .is_some_and(|vehicle| matches!(vehicle.origin, RegistryOrigin::Sim { .. }));
        if !is_sim {
            return Ok(false);
        }
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                delete_sim(tx, Some(sysid.get()))?;
                Ok::<_, StoreError>(())
            })
            .await?;
        self.drop_copies(|vehicle_sysid| vehicle_sysid == sysid);
        Ok(true)
    }

    /// Forgets every sim vehicle and its device, for a GCS that starts with no Studio attached.
    /// Returns how many there were.
    pub async fn forget_sim_vehicles(&self) -> Result<usize, RegistryError> {
        let _write = self.inner.writes.lock().await;
        let count = self
            .inner
            .store
            .write(Durability::Normal, |tx| {
                Ok::<_, StoreError>(delete_sim(tx, None)?)
            })
            .await?;
        let sims: Vec<Sysid> = self
            .vehicles()
            .values()
            .filter(|vehicle| matches!(vehicle.origin, RegistryOrigin::Sim { .. }))
            .map(|vehicle| vehicle.sysid)
            .collect();
        self.drop_copies(|sysid| sims.contains(&sysid));
        Ok(count)
    }

    /// Drops the in-memory copies of the vehicles `gone` names and of the devices paired to them.
    fn drop_copies(&self, gone: impl Fn(Sysid) -> bool) {
        self.inner.devices.send_modify(|devices| {
            Arc::make_mut(devices)
                .retain(|_, device| device.released_at.is_some() || !gone(device.sysid));
        });
        self.inner.vehicles.send_modify(|vehicles| {
            Arc::make_mut(vehicles).retain(|sysid, _| !gone(*sysid));
        });
    }
}

/// Deletes the sim vehicle at `sysid`, or every sim vehicle, with the devices paired to them.
fn delete_sim(
    tx: &simi_store::rusqlite::Transaction<'_>,
    sysid: Option<u8>,
) -> simi_store::rusqlite::Result<usize> {
    tx.execute(
        "DELETE FROM devices WHERE released_at IS NULL AND sysid IN \
         (SELECT sysid FROM registry_vehicles WHERE sim_studio IS NOT NULL \
         AND (?1 IS NULL OR sysid = ?1))",
        params![sysid],
    )?;
    tx.execute(
        "DELETE FROM registry_vehicles WHERE sim_studio IS NOT NULL AND (?1 IS NULL OR sysid = ?1)",
        params![sysid],
    )
}
