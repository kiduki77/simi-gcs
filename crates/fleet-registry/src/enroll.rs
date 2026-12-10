//! Enrolling a companion-equipped vehicle with the pairing code its operator reads off the drone
//! (spec FLT-03, `backend/fleet/vehicle_enrollment_service.py`, `sysid_allocation.py`).
//!
//! Enrollment is idempotent by device id. The drone cannot take a claim back, so a claim whose
//! enrollment did not commit is kept for [`PENDING_TTL`], and the same request sent again, with the
//! same code to the same address, finishes with it. A device that is enrolled and still answers as
//! paired with this GCS is not claimed again, and such a request changes no registered name or
//! hardware: those change through `PATCH /vehicles/{sysid}`.
//!
//! Sysid rules (issue #435):
//! - The sysid is the one the drone declares. A request may name it, and must then name the same
//!   one, since a vehicle registered under another number than it flies as never matches its link.
//! - Only a paired device holds its sysid against other boards. A released device keeps its row
//!   and its last sysid, so the same board gets its number back, and another board may reclaim it.
//! - 0 and 251..=255 are never a vehicle's.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use ops_api::Sysid;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::json;
use simi_http::{Actor, BoxFuture, EventKind, record_audit};
use simi_store::rusqlite::{self, Connection, Row, Transaction, params};
use simi_store::{Durability, StoreError};
use utoipa::ToSchema;

use crate::error::ConflictField;
use crate::vehicle::{Hardware, RegistryOrigin, RegistryPatch, RegistryVehicle, VehicleName};
use crate::{Registry, RegistryError, bad_column, now_ms, patched, write_vehicle};

const ENROLL: EventKind = EventKind::setting("fleet.enrollment.enroll");

/// A companion device this GCS paired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Device {
    pub device_id: String,
    /// The Ed25519 key every connection to it is pinned to, in base64url.
    pub public_key: String,
    /// Where its agent listens, `ip:port`.
    pub address: String,
    #[serde(serialize_with = "sysid_number")]
    #[schema(value_type = u8, minimum = 1, maximum = 250)]
    pub sysid: Sysid,
    /// The X25519 key secrets are sealed to, in base64url.
    pub encryption_key: String,
    pub encryption_key_epoch: u64,
    /// Unix milliseconds.
    pub paired_at: i64,
    /// Unix milliseconds. A released device is paired to no sysid.
    pub released_at: Option<i64>,
    /// The last time a re-pairing replaced the encryption key.
    pub key_change: Option<KeyChange>,
    /// A sim companion a Studio attached. It leaves only with its attachment.
    pub sim: bool,
}

/// A re-pairing replaced a device's encryption key with one of a later epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct KeyChange {
    pub epoch: u64,
    /// Unix milliseconds.
    pub at: i64,
    pub acknowledged_by: Option<String>,
    /// Unix milliseconds.
    pub acknowledged_at: Option<i64>,
}

fn sysid_number<S: Serializer>(sysid: &Sysid, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u8(sysid.get())
}

/// What a drone's checked acknowledgement gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedDevice {
    pub public_key: String,
    pub encryption_key: String,
    pub encryption_key_epoch: u64,
    /// The sysid the drone says it flies as.
    pub declared_sysid: Option<u8>,
}

/// The drones, as enrollment reaches them. The assembly answers through `fleet-agent`.
pub trait DevicePairing: Send + Sync + 'static {
    /// A digest of `code` in its one normalized spelling, so two spellings of one code match.
    /// `None` when `code` cannot be a pairing code.
    fn code_digest(&self, code: &str) -> Option<[u8; 32]>;

    /// Claims the agent at `address`, which must be `device_id`, with `code`. The errors are the
    /// pairing ones of [`RegistryError`].
    fn pair<'a>(
        &'a self,
        address: SocketAddr,
        device_id: &'a str,
        code: &'a str,
    ) -> BoxFuture<'a, Result<ClaimedDevice, RegistryError>>;

    /// Whether `device`, at `address`, still answers as paired with this GCS.
    fn paired_with_us<'a>(&'a self, address: SocketAddr, device: &'a Device)
    -> BoxFuture<'a, bool>;
}

/// `POST /enrollments`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollRequest {
    /// The device the probe found at `address`.
    pub device_id: String,
    /// `ip:port` of the agent, as the probe reports it.
    pub address: String,
    /// The 10 characters `dxsky pair` shows on the drone.
    pub pairing_code: String,
    /// When given, the drone must declare the same one.
    pub sysid: Option<u8>,
    /// Required when the sysid is not registered yet.
    pub name: Option<String>,
    pub hardware: Option<Hardware>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Enrollment {
    pub vehicle: RegistryVehicle,
    pub device: Device,
    /// False when the device was already paired with this GCS and was not claimed again.
    pub claimed: bool,
    /// What the drone declared, or the number it was enrolled with when it was not claimed again.
    pub declared_sysid: Option<u8>,
    /// This enrollment replaced the device's encryption key.
    pub encryption_key_changed: bool,
}

/// How long a claim the drone accepted waits for its enrollment to commit.
pub const PENDING_TTL: Duration = Duration::from_secs(10 * 60);

/// A claim the drone accepted, waiting for its enrollment to commit. Only the request that made
/// it, the same code to the same address, finishes it.
#[derive(Debug, Clone)]
pub(crate) struct Pending {
    claimed: ClaimedDevice,
    code: [u8; 32],
    address: SocketAddr,
    claimed_at: Instant,
}

/// The one spelling of a device id, or `None` when `text` is not one. A real id is `dx-` and 16
/// Crockford base32 digits, as `simi_wire::signing::device_id_for` writes them. Looser here: ASCII
/// letters, digits and `-`, 3 to 64 characters, as the agent bounds it. Windows folds case in
/// paths, so two spellings of one id would share an archive directory. The canonical spelling is
/// the drone's: lowercase through the first `-`, uppercase after it.
pub(crate) fn canonical_device_id(text: &str) -> Option<String> {
    let valid = (3..=64).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    if !valid {
        return None;
    }
    let split = text.find('-').map_or(0, |dash| dash + 1);
    let (prefix, digits) = text.split_at(split);
    Some(prefix.to_ascii_lowercase() + &digits.to_ascii_uppercase())
}

const DEVICE_COLUMNS: &str = "device_id, public_key, address, sysid, encryption_key, \
    encryption_key_epoch, paired_at, released_at, key_changed_epoch, key_changed_at, \
    key_change_acknowledged_by, key_change_acknowledged_at, sim";

fn device_row(row: &Row<'_>) -> rusqlite::Result<Device> {
    let sysid: u8 = row.get(3)?;
    let epoch = |at: usize| -> rusqlite::Result<Option<u64>> {
        row.get::<_, Option<i64>>(at)?
            .map(|value| u64::try_from(value).map_err(|_| bad_column(at, format!("epoch {value}"))))
            .transpose()
    };
    let key_change = match (epoch(8)?, row.get::<_, Option<i64>>(9)?) {
        (Some(epoch), Some(at)) => Some(KeyChange {
            epoch,
            at,
            acknowledged_by: row.get(10)?,
            acknowledged_at: row.get(11)?,
        }),
        _ => None,
    };
    Ok(Device {
        device_id: row.get(0)?,
        public_key: row.get(1)?,
        address: row.get(2)?,
        sysid: Sysid::new(sysid).ok_or_else(|| bad_column(3, format!("sysid {sysid}")))?,
        encryption_key: row.get(4)?,
        encryption_key_epoch: epoch(5)?.unwrap_or_default(),
        paired_at: row.get(6)?,
        released_at: row.get(7)?,
        key_change,
        sim: row.get(12)?,
    })
}

pub(crate) fn load_devices(conn: &Connection) -> rusqlite::Result<Vec<Device>> {
    let mut statement = conn.prepare(&format!("SELECT {DEVICE_COLUMNS} FROM devices"))?;
    statement
        .query_map([], device_row)?
        .collect::<rusqlite::Result<Vec<_>>>()
}

fn write_device(tx: &Transaction<'_>, device: &Device) -> rusqlite::Result<()> {
    let epoch = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    let change = device.key_change.as_ref();
    tx.execute(
        &format!(
            "INSERT INTO devices ({DEVICE_COLUMNS}) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
             ON CONFLICT (device_id) DO UPDATE SET public_key = excluded.public_key, \
             address = excluded.address, sysid = excluded.sysid, \
             encryption_key = excluded.encryption_key, \
             encryption_key_epoch = excluded.encryption_key_epoch, \
             paired_at = excluded.paired_at, released_at = excluded.released_at, \
             key_changed_epoch = excluded.key_changed_epoch, \
             key_changed_at = excluded.key_changed_at, \
             key_change_acknowledged_by = excluded.key_change_acknowledged_by, \
             key_change_acknowledged_at = excluded.key_change_acknowledged_at"
        ),
        params![
            device.device_id,
            device.public_key,
            device.address,
            device.sysid.get(),
            device.encryption_key,
            epoch(device.encryption_key_epoch),
            device.paired_at,
            device.released_at,
            change.map(|change| epoch(change.epoch)),
            change.map(|change| change.at),
            change.and_then(|change| change.acknowledged_by.clone()),
            change.and_then(|change| change.acknowledged_at),
            device.sim,
        ],
    )?;
    Ok(())
}

/// The fields of `current` that `patch` would change. A device that was not claimed again changes
/// nothing about its vehicle.
fn changed_fields(
    current: &RegistryVehicle,
    patch: &RegistryPatch,
) -> Result<Vec<ConflictField>, RegistryError> {
    let mut fields = Vec::new();
    if let Some(name) = patch.name.as_deref().map(VehicleName::parse).transpose()?
        && name != current.name
    {
        fields.push(ConflictField::Name);
    }
    if let Some(hardware) = patch
        .hardware
        .clone()
        .map(Hardware::normalized)
        .transpose()?
        && hardware != current.hardware
    {
        fields.push(ConflictField::Hardware);
    }
    Ok(fields)
}

/// The paired device other than `device_id` that holds `sysid`.
fn holder<'a>(devices: &'a crate::Devices, sysid: Sysid, device_id: &str) -> Option<&'a Device> {
    devices.values().find(|other| {
        other.released_at.is_none() && other.sysid == sysid && other.device_id != device_id
    })
}

impl Registry {
    /// Enrolls the device at the request's address and registers its vehicle, audited in the same
    /// transaction. What can be refused without the drone is refused before the claim, which the
    /// drone cannot take back.
    pub async fn enroll(
        &self,
        request: EnrollRequest,
        pairing: &dyn DevicePairing,
        actor: Actor,
    ) -> Result<Enrollment, RegistryError> {
        self.enroll_as(request, RegistryOrigin::Real, pairing, actor)
            .await
    }

    /// Enrolls the device and registers its vehicle as from `origin`. A sim vehicle is registered
    /// hidden, and only when both its sysid and its device are new to this GCS.
    pub(crate) async fn enroll_as(
        &self,
        mut request: EnrollRequest,
        origin: RegistryOrigin,
        pairing: &dyn DevicePairing,
        actor: Actor,
    ) -> Result<Enrollment, RegistryError> {
        request.device_id =
            canonical_device_id(&request.device_id).ok_or(RegistryError::InvalidDeviceId)?;
        self.refuse_case_variant(&request.device_id)?;
        let code = pairing
            .code_digest(&request.pairing_code)
            .ok_or(RegistryError::PairingCodeInvalid)?;
        let address: SocketAddr = request
            .address
            .trim()
            .parse()
            .map_err(|_| RegistryError::InvalidAddress)?;
        let requested = request
            .sysid
            .map(|sysid| Sysid::new(sysid).ok_or(RegistryError::InvalidSysid))
            .transpose()?;
        let patch = RegistryPatch {
            name: request.name.clone(),
            hardware: request.hardware.clone(),
            ..RegistryPatch::default()
        };
        match origin {
            RegistryOrigin::Real => self.refuse_real(requested, &request.device_id)?,
            RegistryOrigin::Sim { .. } => self.refuse_sim(requested, &request.device_id)?,
        }
        if let Some(sysid) = requested {
            if let Some(other) = holder(&self.devices(), sysid, &request.device_id) {
                return Err(RegistryError::SysidTaken {
                    sysid: sysid.get(),
                    device_id: other.device_id.clone(),
                });
            }
            patched(&self.vehicles(), sysid, &patch, now_ms())?;
        } else {
            // Validates the name and hardware before anything reaches the drone.
            patch.name.as_deref().map(VehicleName::parse).transpose()?;
            patch
                .hardware
                .clone()
                .map(Hardware::normalized)
                .transpose()?;
        }

        let (claimed, fresh) = self
            .claim(&request, address, code, pairing, Instant::now())
            .await?;
        let committed = self
            .commit_enrollment(
                &request.device_id,
                address,
                requested,
                &claimed,
                fresh,
                patch,
                origin,
                actor,
            )
            .await;
        if committed.is_ok() {
            self.inner
                .pending
                .lock()
                .expect("pending lock")
                .remove(&request.device_id);
        }
        committed
    }

    /// The device's claim: a pending one, none when it is still paired with us, or a new one.
    async fn claim(
        &self,
        request: &EnrollRequest,
        address: SocketAddr,
        code: [u8; 32],
        pairing: &dyn DevicePairing,
        now: Instant,
    ) -> Result<(ClaimedDevice, bool), RegistryError> {
        let device_id = &request.device_id;
        let pending = {
            let mut pending = self.inner.pending.lock().expect("pending lock");
            pending
                .retain(|_, claim| now.saturating_duration_since(claim.claimed_at) < PENDING_TTL);
            pending.get(device_id).cloned()
        };
        if let Some(pending) = pending {
            let mut fields = Vec::new();
            if pending.code != code {
                fields.push(ConflictField::PairingCode);
            }
            if pending.address != address {
                fields.push(ConflictField::Address);
            }
            if !fields.is_empty() {
                return Err(RegistryError::EnrollmentConflict { fields });
            }
            return Ok((pending.claimed, true));
        }
        let enrolled = self
            .devices()
            .get(device_id)
            .filter(|device| device.released_at.is_none())
            .cloned();
        if let Some(device) = enrolled
            && pairing.paired_with_us(address, &device).await
        {
            let claimed = ClaimedDevice {
                public_key: device.public_key,
                encryption_key: device.encryption_key,
                encryption_key_epoch: device.encryption_key_epoch,
                declared_sysid: Some(device.sysid.get()),
            };
            return Ok((claimed, false));
        }
        let claimed = pairing
            .pair(address, device_id, &request.pairing_code)
            .await?;
        self.inner.pending.lock().expect("pending lock").insert(
            device_id.clone(),
            Pending {
                claimed: claimed.clone(),
                code,
                address,
                claimed_at: now,
            },
        );
        Ok((claimed, true))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one enrollment's parts, used once"
    )]
    async fn commit_enrollment(
        &self,
        device_id: &str,
        address: SocketAddr,
        requested: Option<Sysid>,
        claimed: &ClaimedDevice,
        fresh: bool,
        patch: RegistryPatch,
        origin: RegistryOrigin,
        actor: Actor,
    ) -> Result<Enrollment, RegistryError> {
        let _write = self.inner.writes.lock().await;
        self.refuse_case_variant(device_id)?;
        let sim = origin != RegistryOrigin::Real;
        if sim {
            self.refuse_sim(requested, device_id)?;
        }
        let devices = self.devices();
        let declared = claimed
            .declared_sysid
            .map(|sysid| Sysid::new(sysid).ok_or(RegistryError::InvalidSysid))
            .transpose()?;
        let sysid = match (requested, declared) {
            (Some(requested), Some(declared)) if requested != declared => {
                return Err(RegistryError::SysidMismatch {
                    declared: declared.get(),
                    requested: requested.get(),
                });
            }
            (Some(sysid), _) | (None, Some(sysid)) => sysid,
            (None, None) => return Err(RegistryError::SysidRequired),
        };
        if !sim {
            self.refuse_real(Some(sysid), device_id)?;
        }
        if let Some(other) = holder(&devices, sysid, device_id) {
            return Err(RegistryError::SysidTaken {
                sysid: sysid.get(),
                device_id: other.device_id.clone(),
            });
        }
        if !fresh && let Some(current) = self.vehicles().get(&sysid) {
            let fields = changed_fields(current, &patch)?;
            if !fields.is_empty() {
                return Err(RegistryError::EnrollmentConflict { fields });
            }
        }
        let now = now_ms();
        let previous = devices.get(device_id);
        if previous.is_some_and(|previous| previous.public_key != claimed.public_key) {
            tracing::error!(
                device_id,
                "a device id came back with another key, nothing stored"
            );
            return Err(RegistryError::DeviceIdentityMismatch);
        }
        let (key_change, key_changed) = match previous {
            Some(previous) if previous.encryption_key != claimed.encryption_key => {
                if claimed.encryption_key_epoch <= previous.encryption_key_epoch {
                    tracing::error!(
                        device_id,
                        stored = previous.encryption_key_epoch,
                        offered = claimed.encryption_key_epoch,
                        "an encryption key of an epoch not later than the stored one, nothing stored"
                    );
                    return Err(RegistryError::DeviceIdentityMismatch);
                }
                let change = KeyChange {
                    epoch: claimed.encryption_key_epoch,
                    at: now,
                    acknowledged_by: None,
                    acknowledged_at: None,
                };
                (Some(change), true)
            }
            Some(previous) => (previous.key_change.clone(), false),
            None => (None, false),
        };
        let device = Device {
            device_id: device_id.to_owned(),
            public_key: claimed.public_key.clone(),
            address: address.to_string(),
            sysid,
            encryption_key: claimed.encryption_key.clone(),
            encryption_key_epoch: claimed.encryption_key_epoch,
            paired_at: match previous {
                Some(previous) if previous.released_at.is_none() && !fresh => previous.paired_at,
                _ => now,
            },
            released_at: None,
            key_change,
            sim,
        };
        let (mut vehicle, _) = patched(&self.vehicles(), sysid, &patch, now)?;
        if sim {
            vehicle.visible = false;
            vehicle.origin = origin;
        }

        let (device_row, vehicle_row) = (device.clone(), vehicle.clone());
        let audited = json!({
            "device_id": device_id,
            "sysid": sysid.get(),
            "address": device.address,
            "claimed": fresh,
            "encryption_key_changed": key_changed,
            "name": vehicle.name.as_str(),
            "hardware": patch.hardware.as_ref().map(|_| &vehicle.hardware),
            "origin": &vehicle.origin,
        });
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                write_device(tx, &device_row)?;
                write_vehicle(tx, &vehicle_row)?;
                record_audit(tx, &actor, ENROLL, "/api/fleet/v1/enrollments", &audited)?;
                Ok::<_, StoreError>(())
            })
            .await?;
        let stored = device.clone();
        self.inner.devices.send_modify(|devices| {
            std::sync::Arc::make_mut(devices).insert(stored.device_id.clone(), stored);
        });
        self.commit_vehicle(vehicle.clone());
        if key_changed {
            tracing::warn!(
                device_id,
                epoch = claimed.encryption_key_epoch,
                "device encryption key replaced"
            );
        }
        Ok(Enrollment {
            vehicle,
            device,
            claimed: fresh,
            declared_sysid: declared.map(Sysid::get),
            encryption_key_changed: key_changed,
        })
    }

    /// A real enrollment never takes a sim vehicle's sysid or its companion's device id: that
    /// vehicle leaves only when its Studio detaches it.
    fn refuse_real(&self, sysid: Option<Sysid>, device_id: &str) -> Result<(), RegistryError> {
        let sim_row = sysid.and_then(|sysid| {
            self.vehicles()
                .get(&sysid)
                .filter(|vehicle| vehicle.origin != RegistryOrigin::Real)
                .map(|vehicle| vehicle.sysid)
        });
        let sim_device = self
            .devices()
            .get(device_id)
            .filter(|device| device.sim)
            .map(|device| device.sysid);
        match sim_row.or(sim_device) {
            Some(sysid) => Err(RegistryError::SimVehicle { sysid: sysid.get() }),
            None => Ok(()),
        }
    }

    /// A stored device whose id differs from `device_id` only in case, as a row written before ids
    /// had one spelling, would share its archive directory on Windows.
    fn refuse_case_variant(&self, device_id: &str) -> Result<(), RegistryError> {
        match self
            .devices()
            .keys()
            .find(|stored| *stored != device_id && stored.eq_ignore_ascii_case(device_id))
        {
            Some(stored) => Err(RegistryError::DeviceIdCaseVariant {
                device_id: stored.clone(),
            }),
            None => Ok(()),
        }
    }

    /// A sim enrollment names its sysid, and neither the sysid nor the device is known here.
    fn refuse_sim(&self, sysid: Option<Sysid>, device_id: &str) -> Result<(), RegistryError> {
        let sysid = sysid.ok_or(RegistryError::SysidRequired)?;
        if self.vehicles().contains_key(&sysid) {
            return Err(RegistryError::SimSysidRegistered { sysid: sysid.get() });
        }
        if self.devices().contains_key(device_id) {
            return Err(RegistryError::SimDeviceKnown {
                device_id: device_id.to_owned(),
            });
        }
        Ok(())
    }

    /// Marks the recorded key change of the device paired for `sysid` seen by `by`. False when
    /// none is recorded. The key stays the one the drone's identity key vouched for.
    pub async fn acknowledge_key_change(
        &self,
        sysid: Sysid,
        by: &str,
    ) -> Result<bool, RegistryError> {
        let _write = self.inner.writes.lock().await;
        let Some(mut device) = self.paired_device(sysid) else {
            return Ok(false);
        };
        let Some(change) = device.key_change.as_mut() else {
            return Ok(false);
        };
        change.acknowledged_by = Some(by.to_owned());
        change.acknowledged_at = Some(now_ms());
        let row = device.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                write_device(tx, &row)?;
                Ok::<_, StoreError>(())
            })
            .await?;
        self.inner.devices.send_modify(|devices| {
            std::sync::Arc::make_mut(devices).insert(device.device_id.clone(), device);
        });
        Ok(true)
    }
}
