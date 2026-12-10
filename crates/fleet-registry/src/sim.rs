//! Sim vehicles a Studio attaches (spec FLT-07). A sim companion enrolls like a drone's, as a
//! sysid and device new to this GCS, and its vehicle is registered hidden until the attachment
//! shows it. Both are marked sim. A sim row lives only while the attachment does: detaching
//! forgets the row and its device, and so does a GCS that starts, since no Studio is attached
//! then. Only rows and devices marked sim are ever forgotten this way. A forgotten sim vehicle
//! leaves its team.

use std::sync::Arc;

use design_api::VehicleDesignRef;
use ops_api::Sysid;
use simi_http::Actor;
use simi_store::rusqlite::params;
use simi_store::{Durability, StoreError};

use crate::enroll::canonical_device_id;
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

    /// Forgets the sim companion `device_id`, released or not, and the sim vehicle row at its
    /// sysid. Only a device marked sim is forgotten, and only a row marked sim goes with it, so a
    /// real device or vehicle is never touched. False when there was no such device.
    pub async fn forget_sim(&self, device_id: &str) -> Result<bool, RegistryError> {
        let _write = self.inner.writes.lock().await;
        let Some(device) = canonical_device_id(device_id)
            .and_then(|id| self.devices().get(&id).filter(|d| d.sim).cloned())
        else {
            return Ok(false);
        };
        let id = device.device_id.clone();
        let sysid = device.sysid;
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "DELETE FROM devices WHERE device_id = ?1 AND sim = 1",
                    params![id],
                )?;
                tx.execute(
                    "DELETE FROM team_members WHERE sysid IN                      (SELECT sysid FROM registry_vehicles WHERE sysid = ?1 AND sim_studio IS NOT NULL)",
                    params![sysid.get()],
                )?;
                tx.execute(
                    "DELETE FROM registry_vehicles WHERE sysid = ?1 AND sim_studio IS NOT NULL",
                    params![sysid.get()],
                )?;
                Ok::<_, StoreError>(())
            })
            .await?;
        self.inner.devices.send_modify(|devices| {
            Arc::make_mut(devices).remove(&device.device_id);
        });
        let sim = self
            .vehicles()
            .get(&sysid)
            .is_some_and(|vehicle| vehicle.origin != RegistryOrigin::Real);
        if sim {
            self.commit_left_team(sysid);
        }
        self.inner.vehicles.send_modify(|vehicles| {
            Arc::make_mut(vehicles)
                .retain(|at, vehicle| *at != sysid || vehicle.origin == RegistryOrigin::Real);
        });
        Ok(true)
    }

    /// Forgets every sim vehicle row and every sim device, released ones too, for a GCS that
    /// starts with no Studio attached. Returns how many sim vehicles there were.
    pub async fn forget_sim_vehicles(&self) -> Result<usize, RegistryError> {
        let _write = self.inner.writes.lock().await;
        let count = self
            .inner
            .store
            .write(Durability::Normal, |tx| {
                tx.execute("DELETE FROM devices WHERE sim = 1", [])?;
                tx.execute(
                    "DELETE FROM team_members WHERE sysid IN                      (SELECT sysid FROM registry_vehicles WHERE sim_studio IS NOT NULL)",
                    [],
                )?;
                let rows = tx.execute(
                    "DELETE FROM registry_vehicles WHERE sim_studio IS NOT NULL",
                    [],
                )?;
                Ok::<_, StoreError>(rows)
            })
            .await?;
        self.inner.devices.send_modify(|devices| {
            Arc::make_mut(devices).retain(|_, device| !device.sim);
        });
        let sims: Vec<Sysid> = self
            .vehicles()
            .values()
            .filter(|vehicle| vehicle.origin != RegistryOrigin::Real)
            .map(|vehicle| vehicle.sysid)
            .collect();
        for sysid in sims {
            self.commit_left_team(sysid);
        }
        self.inner.vehicles.send_modify(|vehicles| {
            Arc::make_mut(vehicles).retain(|_, vehicle| vehicle.origin == RegistryOrigin::Real);
        });
        Ok(count)
    }
}
