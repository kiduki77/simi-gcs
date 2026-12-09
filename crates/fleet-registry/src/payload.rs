//! Payload units (spec FLT-13): the physical cameras and gimbals an admin owns, each one
//! catalog part with a serial. A removed unit keeps its row, because mount history names it.

use std::sync::Arc;

use catalog_api::{CatalogRead, PartKind, PartRef};
use design_api::PartId;
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::{self, OptionalExtension, Row, Transaction, params};
use simi_store::{Durability, StoreError};
use utoipa::ToSchema;

use crate::{MAX_NOTES_CHARS, Registry, RegistryError, bad_column, now_ms};

const CREATE: EventKind = EventKind::setting("fleet.payload_unit.create");
const UPDATE: EventKind = EventKind::setting("fleet.payload_unit.update");
const REMOVE: EventKind = EventKind::setting("fleet.payload_unit.remove");

/// The kinds of part that mount on a station.
const PAYLOAD_KINDS: [PartKind; 4] = [
    PartKind::Camera,
    PartKind::Gimbal,
    PartKind::GimbalCamera,
    PartKind::MiscPayload,
];

pub(crate) fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source works");
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    let hex = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

pub(crate) fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

macro_rules! uuid_id {
    ($name:ident) => {
        /// A random lowercase UUID, never reused.
        #[derive(
            Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
        )]
        #[serde(try_from = "String", into = "String")]
        #[schema(value_type = String, pattern = "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: &str) -> Option<$name> {
                $crate::payload::is_uuid(text).then(|| $name(text.to_owned()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub(crate) fn generate() -> $name {
                $name($crate::payload::random_uuid())
            }
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(text: String) -> Result<$name, &'static str> {
                $name::parse(&text).ok_or("not a lowercase UUID")
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.0
            }
        }
    };
}

pub(crate) use uuid_id;

uuid_id!(PayloadUnitId);
uuid_id!(MountId);

/// A maker's serial number: trimmed, 1 to 100 characters, no control characters.
pub const MAX_SERIAL_CHARS: usize = 100;

/// One physical payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PayloadUnit {
    pub id: PayloadUnitId,
    /// The catalog revision this unit is.
    pub part: PartRef,
    pub kind: PartKind,
    pub serial: Option<String>,
    pub notes: String,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Unix milliseconds.
    pub updated_at: i64,
}

/// What an admin sets on a unit. Creating and changing take the whole unit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PayloadUnitInput {
    /// A camera, gimbal, gimbal camera or misc payload revision in the catalog.
    pub part: PartRef,
    /// Empty or absent for none. Unique per part among units in use.
    pub serial: Option<String>,
    /// At most 2000 characters.
    #[serde(default)]
    pub notes: String,
}

/// An input that passed every check that needs no database.
struct Checked {
    part: PartRef,
    kind: PartKind,
    serial: Option<String>,
    notes: String,
}

pub(crate) const UNIT_COLUMNS: &str =
    "id, part_id, part_revision, part_kind, serial, notes, created_at, updated_at";

fn kind_of(text: &str) -> Option<PartKind> {
    PAYLOAD_KINDS
        .into_iter()
        .find(|kind| kind_name(*kind) == text)
}

fn kind_name(kind: PartKind) -> &'static str {
    match kind {
        PartKind::Camera => "camera",
        PartKind::Gimbal => "gimbal",
        PartKind::GimbalCamera => "gimbal_camera",
        PartKind::MiscPayload => "misc_payload",
        PartKind::Motor => "motor",
        PartKind::Propeller => "propeller",
        PartKind::Frame => "frame",
        PartKind::Battery => "battery",
        PartKind::Esc => "esc",
    }
}

pub(crate) fn part_ref(row: &Row<'_>, id_at: usize) -> rusqlite::Result<PartRef> {
    let id: String = row.get(id_at)?;
    Ok(PartRef {
        id: PartId::parse(&id).map_err(|_| bad_column(id_at, format!("part id {id}")))?,
        revision: row.get(id_at + 1)?,
    })
}

fn unit_row(row: &Row<'_>) -> rusqlite::Result<PayloadUnit> {
    let id: String = row.get(0)?;
    let kind: String = row.get(3)?;
    Ok(PayloadUnit {
        id: PayloadUnitId::parse(&id).ok_or_else(|| bad_column(0, format!("unit id {id}")))?,
        part: part_ref(row, 1)?,
        kind: kind_of(&kind).ok_or_else(|| bad_column(3, format!("part kind {kind}")))?,
        serial: row.get(4)?,
        notes: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

/// The unit `id` in use, inside a transaction.
pub(crate) fn unit_in_use(
    tx: &Transaction<'_>,
    id: &PayloadUnitId,
) -> Result<Option<PayloadUnit>, StoreError> {
    Ok(tx
        .query_row(
            &format!(
                "SELECT {UNIT_COLUMNS} FROM payload_units WHERE id = ?1 AND removed_at IS NULL"
            ),
            [id.as_str()],
            unit_row,
        )
        .optional()?)
}

fn serial_taken(
    tx: &Transaction<'_>,
    part: &PartId,
    serial: Option<&str>,
    except: Option<&PayloadUnitId>,
) -> Result<bool, StoreError> {
    let Some(serial) = serial else {
        return Ok(false);
    };
    Ok(tx
        .query_row(
            "SELECT 1 FROM payload_units WHERE part_id = ?1 AND serial = ?2 \
             AND removed_at IS NULL AND id IS NOT ?3",
            params![part.as_str(), serial, except.map(PayloadUnitId::as_str)],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Where `unit` is mounted now, as `(sysid, station)`.
fn open_mount_of(
    tx: &Transaction<'_>,
    unit: &PayloadUnitId,
) -> Result<Option<(u8, String)>, StoreError> {
    Ok(tx
        .query_row(
            "SELECT sysid, station FROM mounts WHERE unit = ?1 AND unmounted_at IS NULL",
            [unit.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

fn mounted_error((sysid, station): (u8, String)) -> RegistryError {
    RegistryError::PayloadUnitMounted { sysid, station }
}

pub(crate) enum Written<T> {
    Done(T),
    Refused(RegistryError),
}

impl<T> Written<T> {
    pub(crate) fn into_result(self) -> Result<T, RegistryError> {
        match self {
            Written::Done(value) => Ok(value),
            Written::Refused(error) => Err(error),
        }
    }
}

/// Payload units and their mounts on registered vehicles. Built over the registry, whose
/// vehicles and designs say where a unit can mount, and the catalog, which says what a unit
/// is.
#[derive(Clone)]
pub struct Payloads {
    pub(crate) registry: Registry,
    catalog: Arc<dyn CatalogRead>,
}

impl Payloads {
    /// The store behind `registry` must have [`crate::MIGRATIONS`] applied.
    pub fn new(registry: Registry, catalog: Arc<dyn CatalogRead>) -> Payloads {
        Payloads { registry, catalog }
    }

    pub fn routes(&self) -> simi_http::Routes {
        crate::payload_routes::routes(self.clone())
    }

    async fn check(&self, input: PayloadUnitInput) -> Result<Checked, RegistryError> {
        let serial = match input.serial.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(serial) => {
                let chars = serial.chars().count();
                if chars > MAX_SERIAL_CHARS || serial.chars().any(char::is_control) {
                    return Err(RegistryError::InvalidSerial);
                }
                Some(serial.to_owned())
            }
        };
        if input.notes.chars().count() > MAX_NOTES_CHARS {
            return Err(RegistryError::PayloadNotesTooLong);
        }
        let detail = self
            .catalog
            .resolve(input.part.clone())
            .await
            .map_err(|_| RegistryError::CatalogUnavailable)?
            .ok_or(RegistryError::PartNotFound)?;
        let kind = detail.summary.spec.kind();
        if !PAYLOAD_KINDS.contains(&kind) {
            return Err(RegistryError::NotAPayloadPart(kind));
        }
        Ok(Checked {
            part: input.part,
            kind,
            serial,
            notes: input.notes,
        })
    }

    /// The units in use, oldest first.
    pub async fn units(&self) -> Result<Vec<PayloadUnit>, RegistryError> {
        Ok(self
            .registry
            .inner
            .store
            .read(|conn| {
                let mut statement = conn.prepare(&format!(
                    "SELECT {UNIT_COLUMNS} FROM payload_units WHERE removed_at IS NULL \
                     ORDER BY created_at, id"
                ))?;
                let rows = statement
                    .query_map([], unit_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await?)
    }

    pub async fn create_unit(
        &self,
        input: PayloadUnitInput,
        actor: Actor,
    ) -> Result<PayloadUnit, RegistryError> {
        let checked = self.check(input).await?;
        let now = now_ms();
        let unit = PayloadUnit {
            id: PayloadUnitId::generate(),
            part: checked.part,
            kind: checked.kind,
            serial: checked.serial,
            notes: checked.notes,
            created_at: now,
            updated_at: now,
        };
        let row = unit.clone();
        self.registry
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                if serial_taken(tx, &row.part.id, row.serial.as_deref(), None)? {
                    return Ok(Written::Refused(RegistryError::SerialTaken));
                }
                tx.execute(
                    &format!(
                        "INSERT INTO payload_units ({UNIT_COLUMNS}) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
                    ),
                    params![
                        row.id.as_str(),
                        row.part.id.as_str(),
                        row.part.revision,
                        kind_name(row.kind),
                        row.serial,
                        row.notes,
                        row.created_at,
                        row.updated_at,
                    ],
                )?;
                audit_unit(tx, &actor, CREATE, &row)?;
                Ok::<_, StoreError>(Written::Done(()))
            })
            .await?
            .into_result()?;
        Ok(unit)
    }

    /// Replaces a unit's part, serial and notes. A mounted unit keeps its part: the mount
    /// recorded the part it was mounted as.
    pub async fn update_unit(
        &self,
        id: PayloadUnitId,
        input: PayloadUnitInput,
        actor: Actor,
    ) -> Result<PayloadUnit, RegistryError> {
        let checked = self.check(input).await?;
        let now = now_ms();
        self.registry
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let Some(current) = unit_in_use(tx, &id)? else {
                    return Ok(Written::Refused(RegistryError::PayloadUnitNotFound));
                };
                if current.part != checked.part
                    && let Some(at) = open_mount_of(tx, &id)?
                {
                    return Ok(Written::Refused(mounted_error(at)));
                }
                if serial_taken(tx, &checked.part.id, checked.serial.as_deref(), Some(&id))? {
                    return Ok(Written::Refused(RegistryError::SerialTaken));
                }
                let unit = PayloadUnit {
                    part: checked.part,
                    kind: checked.kind,
                    serial: checked.serial,
                    notes: checked.notes,
                    updated_at: now,
                    ..current
                };
                tx.execute(
                    "UPDATE payload_units SET part_id = ?2, part_revision = ?3, part_kind = ?4, \
                     serial = ?5, notes = ?6, updated_at = ?7 WHERE id = ?1",
                    params![
                        unit.id.as_str(),
                        unit.part.id.as_str(),
                        unit.part.revision,
                        kind_name(unit.kind),
                        unit.serial,
                        unit.notes,
                        unit.updated_at,
                    ],
                )?;
                audit_unit(tx, &actor, UPDATE, &unit)?;
                Ok::<_, StoreError>(Written::Done(unit))
            })
            .await?
            .into_result()
    }

    /// Takes a unit out of use. Its row stays for the mount history. A mounted unit is
    /// unmounted first.
    pub async fn remove_unit(&self, id: PayloadUnitId, actor: Actor) -> Result<(), RegistryError> {
        let now = now_ms();
        self.registry
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let Some(unit) = unit_in_use(tx, &id)? else {
                    return Ok(Written::Refused(RegistryError::PayloadUnitNotFound));
                };
                if let Some(at) = open_mount_of(tx, &id)? {
                    return Ok(Written::Refused(mounted_error(at)));
                }
                tx.execute(
                    "UPDATE payload_units SET removed_at = ?2, updated_at = ?2 WHERE id = ?1",
                    params![id.as_str(), now],
                )?;
                audit_unit(tx, &actor, REMOVE, &unit)?;
                Ok::<_, StoreError>(Written::Done(()))
            })
            .await?
            .into_result()
    }
}

/// The serial itself stays out of the audit log; only whether there is one.
fn audit_unit(
    tx: &Transaction<'_>,
    actor: &Actor,
    kind: EventKind,
    unit: &PayloadUnit,
) -> rusqlite::Result<()> {
    let target = format!("/api/fleet/v1/payload-units/{}", unit.id.as_str());
    let audited = json!({
        "unit": unit.id.as_str(),
        "part": unit.part,
        "has_serial": unit.serial.is_some(),
    });
    record_audit(tx, actor, kind, &target, &audited)
}
