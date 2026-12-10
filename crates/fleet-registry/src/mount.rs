//! Mounting payload units on a vehicle's stations (spec FLT-14) and what was mounted when
//! (FLT-15). Every mount and unmount is one transaction with its audit row, and takes that
//! row's time, so mount times and the audit log share one clock and one format.

use std::num::NonZeroU8;

use catalog_api::PartRef;
use design_api::StationId;
use ops_api::Sysid;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::json;
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::{self, OptionalExtension, Row, Transaction, params};
use simi_store::{Durability, StoreError};
use utoipa::ToSchema;

use crate::payload::{MountId, PayloadUnitId, Written, part_ref, unit_in_use};
use crate::{Payloads, RegistryError, bad_column};

const MOUNT: EventKind = EventKind::setting("fleet.payload.mount");
const UNMOUNT: EventKind = EventKind::setting("fleet.payload.unmount");

/// A payload's MAVLink component id. 0 addresses every component, so a payload never has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[schema(value_type = u8, minimum = 1, maximum = 255)]
pub struct MavComponent(NonZeroU8);

impl MavComponent {
    /// `MAV_COMP_ID_CAMERA`.
    pub const CAMERA: MavComponent = MavComponent(NonZeroU8::new(100).unwrap());

    pub fn new(id: u8) -> Option<MavComponent> {
        NonZeroU8::new(id).map(MavComponent)
    }

    pub fn get(self) -> u8 {
        self.0.get()
    }
}

/// A time as the audit log writes it: UTC with milliseconds, `2026-12-08T09:00:00.000Z`.
/// The fixed width makes text order time order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[schema(value_type = String, example = "2026-12-08T09:00:00.000Z")]
pub struct AuditTime(String);

impl AuditTime {
    /// `text` already in the audit form, as SQLite's `strftime('%Y-%m-%dT%H:%M:%fZ', ..)` writes
    /// it.
    pub fn from_audit(text: &str) -> Option<AuditTime> {
        let b = text.as_bytes();
        let digits = |at: &[usize]| at.iter().all(|i| b.get(*i).is_some_and(u8::is_ascii_digit));
        let shaped = b.len() == 24
            && digits(&[0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 22])
            && [
                (4, b'-'),
                (7, b'-'),
                (10, b'T'),
                (13, b':'),
                (16, b':'),
                (19, b'.'),
                (23, b'Z'),
            ]
            .iter()
            .all(|(i, c)| b[*i] == *c);
        shaped.then(|| AuditTime(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// RFC 3339 `YYYY-MM-DDTHH:MM:SS[.fff](Z|±HH:MM)`, the form the audit page's filters take, naming
/// a real instant. SQLite would turn 24:00, 30 February or a leap second into some other time, and
/// the route would answer with it, so those are refused here and SQLite only reformats.
pub(crate) fn is_rfc3339(time: &str) -> bool {
    has_rfc3339_shape(time)
        && time.get(17..19) != Some("60")
        && time::OffsetDateTime::parse(time, &time::format_description::well_known::Rfc3339).is_ok()
}

fn has_rfc3339_shape(time: &str) -> bool {
    let b = time.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|p| p.iter().all(u8::is_ascii_digit));
    let shaped = digits(0..4)
        && b.get(4) == Some(&b'-')
        && digits(5..7)
        && b.get(7) == Some(&b'-')
        && digits(8..10)
        && b.get(10) == Some(&b'T')
        && digits(11..13)
        && b.get(13) == Some(&b':')
        && digits(14..16)
        && b.get(16) == Some(&b':')
        && digits(17..19);
    if !shaped {
        return false;
    }
    let mut rest = &time[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let end = fraction
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(fraction.len());
        if end == 0 {
            return false;
        }
        rest = &fraction[end..];
    }
    match rest.as_bytes() {
        [b'Z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => [h1, h2, m1, m2].iter().all(|d| d.is_ascii_digit()),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Unmounted {
    pub at: AuditTime,
    /// The audit log's actor: `user:<name>`.
    pub by: String,
}

/// One unit on one station of one vehicle, from mounting to unmounting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Mount {
    pub id: MountId,
    #[serde(serialize_with = "sysid_number")]
    #[schema(value_type = u8, minimum = 1, maximum = 250)]
    pub sysid: Sysid,
    pub station: StationId,
    pub unit: PayloadUnitId,
    /// The unit's part when it was mounted.
    pub part: PartRef,
    pub component: MavComponent,
    pub mounted_at: AuditTime,
    /// The audit log's actor: `user:<name>`.
    pub mounted_by: String,
    /// Null while the unit is on the vehicle.
    pub unmounted: Option<Unmounted>,
}

fn sysid_number<S: Serializer>(sysid: &Sysid, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u8(sysid.get())
}

/// The mounts of `history` that held at `at`. A mount holds from its mount time, inclusive,
/// to its unmount time, exclusive, so a unit swapped in one transaction is never on a station
/// twice at once.
pub fn mounted_at(history: &[Mount], at: &AuditTime) -> Vec<Mount> {
    history
        .iter()
        .filter(|mount| {
            mount.mounted_at <= *at
                && mount
                    .unmounted
                    .as_ref()
                    .is_none_or(|unmounted| unmounted.at > *at)
        })
        .cloned()
        .collect()
}

/// A station a vehicle offers now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct OfferedStation {
    pub id: StationId,
    pub label: String,
    /// The part the vehicle's design puts here.
    pub part: Option<PartRef>,
}

/// Mounting `unit` on a station. Mounting on a station that holds another unit unmounts that
/// unit in the same transaction.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MountRequest {
    /// One of the vehicle's stations.
    pub station: String,
    pub unit: String,
    /// 1 to 255. Default 100, `MAV_COMP_ID_CAMERA`.
    #[schema(minimum = 1, maximum = 255)]
    pub component: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct MountChange {
    pub mount: Mount,
    /// The mount this one ended on its station.
    pub replaced: Option<Mount>,
}

/// What was on a vehicle at one time, with the stations it offers now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VehicleMounts {
    pub at: AuditTime,
    pub stations: Vec<OfferedStation>,
    /// By station.
    pub mounts: Vec<Mount>,
}

const MOUNT_COLUMNS: &str = "id, sysid, station, unit, part_id, part_revision, component, \
     mounted_at, mounted_by, unmounted_at, unmounted_by";

fn mount_row(row: &Row<'_>) -> rusqlite::Result<Mount> {
    let text = |at: usize, what: &str, value: String| bad_column(at, format!("{what} {value}"));
    let id: String = row.get(0)?;
    let sysid: u8 = row.get(1)?;
    let station: String = row.get(2)?;
    let unit: String = row.get(3)?;
    let component: u8 = row.get(6)?;
    let time = |at: usize| -> rusqlite::Result<Option<AuditTime>> {
        row.get::<_, Option<String>>(at)?
            .map(|value| AuditTime::from_audit(&value).ok_or_else(|| text(at, "time", value)))
            .transpose()
    };
    let unmounted = match (time(9)?, row.get::<_, Option<String>>(10)?) {
        (Some(at), Some(by)) => Some(Unmounted { at, by }),
        _ => None,
    };
    Ok(Mount {
        id: MountId::parse(&id).ok_or_else(|| text(0, "mount id", id.clone()))?,
        sysid: Sysid::new(sysid).ok_or_else(|| text(1, "sysid", sysid.to_string()))?,
        station: StationId::parse(&station).map_err(|_| text(2, "station", station.clone()))?,
        unit: PayloadUnitId::parse(&unit).ok_or_else(|| text(3, "unit", unit.clone()))?,
        part: part_ref(row, 4)?,
        component: MavComponent::new(component)
            .ok_or_else(|| text(6, "component", component.to_string()))?,
        mounted_at: time(7)?.ok_or_else(|| text(7, "time", "null".into()))?,
        mounted_by: row.get(8)?,
        unmounted,
    })
}

fn mount_by_id(tx: &Transaction<'_>, id: &str) -> Result<Option<Mount>, StoreError> {
    Ok(tx
        .query_row(
            &format!("SELECT {MOUNT_COLUMNS} FROM mounts WHERE id = ?1"),
            [id],
            mount_row,
        )
        .optional()?)
}

/// An audit row just written: its id, time and actor.
pub(crate) struct AuditRow {
    pub(crate) id: i64,
    pub(crate) at: AuditTime,
    pub(crate) by: String,
}

/// Writes the audit row and answers it, so a mount row can take its time and actor.
pub(crate) fn audit(
    tx: &Transaction<'_>,
    actor: &Actor,
    kind: EventKind,
    target: &str,
    params: &serde_json::Value,
) -> Result<AuditRow, StoreError> {
    record_audit(tx, actor, kind, target, params)?;
    let (id, at, by): (i64, String, String) = tx.query_row(
        "SELECT id, at, actor FROM audit_events WHERE id = last_insert_rowid()",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let at = AuditTime::from_audit(&at)
        .ok_or_else(|| StoreError::from(bad_column(1, format!("audit time {at}"))))?;
    Ok(AuditRow { id, at, by })
}

/// The mounts open on `sysid`, by station.
pub(crate) fn open_mounts(tx: &Transaction<'_>, sysid: Sysid) -> Result<Vec<Mount>, StoreError> {
    let mut statement = tx.prepare(&format!(
        "SELECT {MOUNT_COLUMNS} FROM mounts WHERE sysid = ?1 AND unmounted_at IS NULL          ORDER BY station"
    ))?;
    let rows = statement
        .query_map([sysid.get()], mount_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Closes an open mount at `at`, or at its mount time when the clock stepped back since.
pub(crate) fn close(
    tx: &Transaction<'_>,
    id: &MountId,
    at: &AuditTime,
    by: &str,
) -> Result<Mount, StoreError> {
    tx.execute(
        "UPDATE mounts SET unmounted_at = max(?2, mounted_at), unmounted_by = ?3 WHERE id = ?1",
        params![id.as_str(), at.as_str(), by],
    )?;
    Ok(mount_by_id(tx, id.as_str())?.expect("the mount was just read in this transaction"))
}

/// Stations of a vehicle without a design: the two the old GCS had.
fn default_stations() -> Vec<OfferedStation> {
    [("primary", "주 탑재 자리"), ("secondary", "보조 탑재 자리")]
        .into_iter()
        .map(|(id, label)| OfferedStation {
            id: StationId::parse(id).expect("a valid station id"),
            label: label.to_owned(),
            part: None,
        })
        .collect()
}

impl Payloads {
    /// The stations `sysid` offers: its design's, or the two defaults without a design.
    pub async fn stations(&self, sysid: Sysid) -> Result<Vec<OfferedStation>, RegistryError> {
        Ok(match self.registry.design_of(sysid).await? {
            None => default_stations(),
            Some((file, _)) => file
                .design()
                .stations
                .iter()
                .map(|station| OfferedStation {
                    id: station.id.clone(),
                    label: station.label.clone(),
                    part: station.part.clone(),
                })
                .collect(),
        })
    }

    pub async fn mount(
        &self,
        sysid: Sysid,
        request: MountRequest,
        actor: Actor,
    ) -> Result<MountChange, RegistryError> {
        let component = match request.component {
            None => MavComponent::CAMERA,
            Some(id) => MavComponent::new(id).ok_or(RegistryError::InvalidComponent)?,
        };
        let unit = PayloadUnitId::parse(&request.unit).ok_or(RegistryError::PayloadUnitNotFound)?;
        // Holding the registry's write lock keeps the design, and so the stations, as checked.
        let _write = self.registry.inner.writes.lock().await;
        let stations = self.stations(sysid).await?;
        let station = stations
            .into_iter()
            .find(|offered| offered.id.as_str() == request.station)
            .ok_or(RegistryError::StationNotOffered)?
            .id;
        self.registry
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let Some(unit) = unit_in_use(tx, &unit)? else {
                    return Ok(Written::Refused(RegistryError::PayloadUnitNotFound));
                };
                let open_for_unit: Option<Mount> = tx
                    .query_row(
                        &format!(
                            "SELECT {MOUNT_COLUMNS} FROM mounts \
                             WHERE unit = ?1 AND unmounted_at IS NULL"
                        ),
                        [unit.id.as_str()],
                        mount_row,
                    )
                    .optional()?;
                if let Some(open) = &open_for_unit {
                    let here = open.sysid == sysid && open.station == station;
                    if !here {
                        return Ok(Written::Refused(RegistryError::PayloadUnitMounted {
                            sysid: open.sysid.get(),
                            station: open.station.as_str().to_owned(),
                        }));
                    }
                    if open.component == component {
                        return Ok(Written::Done(MountChange {
                            mount: open.clone(),
                            replaced: None,
                        }));
                    }
                }
                let on_station: Option<Mount> = tx
                    .query_row(
                        &format!(
                            "SELECT {MOUNT_COLUMNS} FROM mounts \
                             WHERE sysid = ?1 AND station = ?2 AND unmounted_at IS NULL"
                        ),
                        params![sysid.get(), station.as_str()],
                        mount_row,
                    )
                    .optional()?;
                let id = MountId::generate();
                let target = format!("/api/fleet/v1/vehicles/{}/mounts", sysid.get());
                let audited = json!({
                    "sysid": sysid.get(),
                    "station": station.as_str(),
                    "unit": unit.id.as_str(),
                    "mount": id.as_str(),
                    "part": unit.part,
                    "component": component.get(),
                    "replaced": on_station.as_ref().map(|old| old.id.as_str()),
                });
                let AuditRow { at, by, .. } = audit(tx, &actor, MOUNT, &target, &audited)?;
                let replaced = on_station
                    .map(|old| close(tx, &old.id, &at, &by))
                    .transpose()?;
                tx.execute(
                    &format!(
                        "INSERT INTO mounts ({MOUNT_COLUMNS}) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL)"
                    ),
                    params![
                        id.as_str(),
                        sysid.get(),
                        station.as_str(),
                        unit.id.as_str(),
                        unit.part.id.as_str(),
                        unit.part.revision,
                        component.get(),
                        at.as_str(),
                        by,
                    ],
                )?;
                let mount = mount_by_id(tx, id.as_str())?.expect("the mount was just written");
                Ok::<_, StoreError>(Written::Done(MountChange { mount, replaced }))
            })
            .await?
            .into_result()
    }

    /// Ends a mount now. Unmounting an ended mount changes nothing and answers it as it is.
    pub async fn unmount(&self, id: &str, actor: Actor) -> Result<Mount, RegistryError> {
        let id = MountId::parse(id).ok_or(RegistryError::MountNotFound)?;
        self.registry
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let Some(mount) = mount_by_id(tx, id.as_str())? else {
                    return Ok(Written::Refused(RegistryError::MountNotFound));
                };
                if mount.unmounted.is_some() {
                    return Ok(Written::Done(mount));
                }
                let target = format!("/api/fleet/v1/mounts/{}/unmount", id.as_str());
                let audited = json!({
                    "sysid": mount.sysid.get(),
                    "station": mount.station.as_str(),
                    "unit": mount.unit.as_str(),
                    "mount": id.as_str(),
                });
                let AuditRow { at, by, .. } = audit(tx, &actor, UNMOUNT, &target, &audited)?;
                Ok::<_, StoreError>(Written::Done(close(tx, &id, &at, &by)?))
            })
            .await?
            .into_result()
    }

    /// Every mount `sysid` ever had, oldest first.
    pub async fn mount_history(&self, sysid: Sysid) -> Result<Vec<Mount>, RegistryError> {
        Ok(self
            .registry
            .inner
            .store
            .read(move |conn| {
                let mut statement = conn.prepare(&format!(
                    "SELECT {MOUNT_COLUMNS} FROM mounts WHERE sysid = ?1 ORDER BY mounted_at, id"
                ))?;
                let rows = statement
                    .query_map([sysid.get()], mount_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await?)
    }

    /// `text` (RFC 3339, any offset) as an audit time, or now on the audit log's clock when
    /// `None`.
    pub async fn audit_time(&self, text: Option<String>) -> Result<AuditTime, RegistryError> {
        if text.as_deref().is_some_and(|text| !is_rfc3339(text)) {
            return Err(RegistryError::InvalidTime);
        }
        let normalized: Option<String> = self
            .registry
            .inner
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1)",
                    [text.as_deref().unwrap_or("now")],
                    |row| row.get(0),
                )
                .map_err(StoreError::from)
            })
            .await?;
        normalized
            .as_deref()
            .and_then(AuditTime::from_audit)
            .ok_or(RegistryError::InvalidTime)
    }

    /// What was mounted on `sysid` at `at`, by station. For sortie judgment as for screens;
    /// `sysid` need not be registered any more.
    pub async fn mounts_at(
        &self,
        sysid: Sysid,
        at: &AuditTime,
    ) -> Result<Vec<Mount>, RegistryError> {
        let mut mounts = mounted_at(&self.mount_history(sysid).await?, at);
        mounts.sort_by(|a, b| a.station.as_str().cmp(b.station.as_str()));
        Ok(mounts)
    }

    /// A sysid no longer registered offers no stations, and its past mounts still read.
    pub async fn vehicle_mounts(
        &self,
        sysid: Sysid,
        at: Option<String>,
    ) -> Result<VehicleMounts, RegistryError> {
        let at = self.audit_time(at).await?;
        let stations = match self.stations(sysid).await {
            Err(RegistryError::VehicleNotRegistered) => Vec::new(),
            stations => stations?,
        };
        let mounts = self.mounts_at(sysid, &at).await?;
        Ok(VehicleMounts {
            at,
            stations,
            mounts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(text: &str) -> AuditTime {
        AuditTime::from_audit(text).unwrap()
    }

    fn mount(id: &str, station: &str, from: &str, to: Option<&str>) -> Mount {
        Mount {
            id: MountId::parse(&format!("00000000-0000-4000-8000-{id:0>12}")).unwrap(),
            sysid: Sysid::new(3).unwrap(),
            station: StationId::parse(station).unwrap(),
            unit: PayloadUnitId::parse("00000000-0000-4000-8000-0000000000aa").unwrap(),
            part: PartRef {
                id: design_api::PartId::parse("cam").unwrap(),
                revision: 1,
            },
            component: MavComponent::CAMERA,
            mounted_at: time(from),
            mounted_by: "user:admin".into(),
            unmounted: to.map(|at| Unmounted {
                at: time(at),
                by: "user:admin".into(),
            }),
        }
    }

    fn ids(mounts: &[Mount]) -> Vec<String> {
        mounts
            .iter()
            .map(|mount| mount.id.as_str()[24..].trim_start_matches('0').to_owned())
            .collect()
    }

    #[test]
    fn mounts_at_time() {
        let history = [
            mount(
                "1",
                "primary",
                "2026-12-08T01:00:00.000Z",
                Some("2026-12-08T02:00:00.000Z"),
            ),
            mount("2", "primary", "2026-12-08T02:00:00.000Z", None),
            mount(
                "3",
                "secondary",
                "2026-12-08T01:30:00.000Z",
                Some("2026-12-08T03:00:00.000Z"),
            ),
        ];
        let at = |text| ids(&mounted_at(&history, &time(text)));
        assert!(
            at("2026-12-08T00:59:59.999Z").is_empty(),
            "before any mount"
        );
        assert_eq!(
            at("2026-12-08T01:00:00.000Z"),
            ["1"],
            "a mount holds from its time"
        );
        assert_eq!(at("2026-12-08T01:45:00.000Z"), ["1", "3"]);
        assert_eq!(
            at("2026-12-08T02:00:00.000Z"),
            ["2", "3"],
            "a swap at one instant shows only the new unit"
        );
        assert_eq!(
            at("2026-12-08T03:00:00.000Z"),
            ["2"],
            "an unmount ends at its time"
        );
        assert_eq!(
            at("2027-01-01T00:00:00.000Z"),
            ["2"],
            "an open mount holds on"
        );
    }

    #[test]
    fn times_take_the_audit_form_only() {
        assert!(AuditTime::from_audit("2026-12-08T09:00:00.000Z").is_some());
        for bad in [
            "2026-12-08T09:00:00Z",
            "2026-12-08T09:00:00.000+09:00",
            "2026-12-08 09:00:00.000Z",
            "",
        ] {
            assert!(AuditTime::from_audit(bad).is_none(), "{bad}");
        }
        assert!(is_rfc3339("2026-12-08T09:00:00+09:00"));
        assert!(is_rfc3339("2026-12-08T09:00:00.5Z"));
        assert!(!is_rfc3339("now"));
        assert!(!is_rfc3339("2026-12-08"));
        for unreal in [
            "2026-10-19T24:00:00+09:00",
            "2026-02-30T00:00:00Z",
            "2026-10-19T23:59:60Z",
            "2026-13-01T00:00:00Z",
        ] {
            assert!(!is_rfc3339(unreal), "{unreal}");
        }
    }

    #[test]
    fn component_zero_is_refused() {
        assert_eq!(MavComponent::new(0), None);
        assert_eq!(MavComponent::new(1).map(MavComponent::get), Some(1));
        assert_eq!(MavComponent::CAMERA.get(), 100);
    }
}
