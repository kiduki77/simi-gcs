//! One lane of a saved plan revision uploaded to one vehicle (MIS-22, MIS-23, spec appendix C):
//! expanded against the vehicle's own home, passed through every gate, the safety values pushed
//! and read back, then the mission transaction. Every upload that reaches the send leaves a row in
//! `mission_uploads` before anything is sent. A mission clear (MIS-25) shares the upload's slot
//! and marks those rows `cleared_at_ms`; it never deletes them.
//!
//! The vehicle and the pre-upload gate are ports the assembly plugs in.

pub mod http;
pub mod resume;
pub mod verify;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use ops_api::link::BoxFuture;
use ops_api::{
    Airborne, Downloaded, FenceName, FixType, LinkEpoch, LinkUnavailable, MissionError, Onboard,
    Permit, Stamp, Sysid,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sim_api::rehearsal::RehearsalId;
use simi_http::{Actor, ApiError, DomainError, EventKind, Params, record_audit};
use simi_mavlink::{CodecError, Firmware, MissionCodec, Profile};
/// The port's own types, for an implementor that does not depend on `simi-mavlink`.
pub use simi_mavlink::{FirmwareVersion, MissionKind, WireItem};
use simi_store::rusqlite::{self, OptionalExtension, params};
use simi_store::{Durability, Store, StoreError};
use utoipa::ToSchema;

use crate::airspace::{self, ExpandedPath, ReturnTo};
use crate::altitude::AltitudePolicy;
use crate::expand::{OrderedMission, expand};
use crate::library::{LibraryError, MissionKey};
use crate::patrol::{PatrolMap, patrol_map};
use crate::plan::{MissionItem, MissionPlan, PlanPoint};
use crate::rehearsal::{RehearsedResult, newest_result};
use crate::reshoot;
use crate::safety::fence_rtl::judge_return_fences;
use crate::safety::push::push_for_upload;
use crate::safety::rtl::judge_returns;
use crate::safety::{
    AckWarning, FirmwareName, HeldPush, OperatorChoice, SafetyApplied, link_code, prepare_safety,
};
use crate::survey::capture_manifest::CaptureManifest;
use crate::survey::world_capture;
use crate::terrain_follow::{FollowConfig, Followed, HomeGround, HomeSource, follow, home_ground};
use crate::validate::{self, Checks, IssueSeverity, PlanFences, PlanIssue, PlanIssueCode};

use self::http::UploadApi;
use self::resume::{ResumeStep, ResumeStepFailure, ResumeView};
use self::verify::LastVerify;

/// How long an upload waits for the vehicle's next HOME_POSITION: three periods of the 1 Hz
/// stream the link asks for.
pub const HOME_WAIT: Duration = Duration::from_secs(3);

/// The vehicle as one upload step reads it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UploadState {
    pub profile: Profile,
    pub firmware_version: Option<FirmwareVersion>,
    pub epoch: LinkEpoch,
    /// `ops_vehicle::status::airborne` at the caller's `now`; `Unknown` while the identity is not
    /// trusted.
    pub airborne: Airborne,
    /// The GPS fix while fresh at the caller's `now`. `None` when never observed or stale.
    pub gps_fix: Option<FixType>,
}

/// Why the vehicle cannot be read, in the spec A-15 order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateRefusal {
    UnknownVehicle,
    Link(LinkUnavailable),
}

/// A HOME_POSITION from the vehicle's own board.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HomeReading {
    pub position: PlanPoint,
    pub reported_amsl_m: f64,
    pub at: Stamp,
    pub epoch: LinkEpoch,
}

/// Why the wait for a home ended without one. The wait itself never times out; the upload bounds
/// it with [`HOME_WAIT`] (`no_home`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeFault {
    EpochChanged,
    IdentityUntrusted,
}

/// The vehicle side of an upload. The assembly implements it over the fleet and the link.
pub trait UploadVehicle: Send + Sync {
    fn state(&self, sysid: Sysid, now: Instant) -> Result<UploadState, StateRefusal>;

    /// The next HOME_POSITION the vehicle sends from now on.
    fn next_home(&self, sysid: Sysid) -> BoxFuture<'_, Result<HomeReading, HomeFault>>;

    /// The mission transaction with the logical `items`. Only a push made for this upload opens
    /// it.
    fn send_mission<'a>(
        &'a self,
        sysid: Sysid,
        items: &'a [WireItem],
        pushed: &'a HeldPush,
    ) -> BoxFuture<'a, Result<(), MissionError>>;

    /// Reads the vehicle's mission without changing it, holding the link's mission slot (spec
    /// A-17). A decode failure does not fail the read (spec A-24).
    fn download_mission(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Downloaded<Vec<WireItem>>, MissionError>>;

    /// MISSION_CLEAR_ALL for the mission only; onboard fences and rally points stay. `Ok` only on
    /// an ACCEPTED ACK.
    fn clear_mission(&self, sysid: Sysid) -> BoxFuture<'_, Result<(), MissionError>>;

    /// The vehicle and the rest of the fleet as a resume judges them (G4-12).
    fn resume_view(&self, sysid: Sysid, now: Instant) -> Result<ResumeView, StateRefusal>;

    /// The resume's steps from `item`, a PX4 wire seq. The steps that went out, or where they
    /// stopped.
    fn resume(
        &self,
        sysid: Sysid,
        item: u16,
    ) -> BoxFuture<'_, Result<Vec<ResumeStep>, ResumeStepFailure>>;

    /// A `mission_uploads` row of `sysid` changed and is committed: a `sending` insert, its
    /// outcome, or a mission clear (G4-16).
    fn mission_recorded(&self, _sysid: Sysid) {}
}

/// The pre-upload checks of spec appendix C-1 to C-4 (G5-30). A refusal is 409 with its code and
/// params.
pub trait UploadGate: Send + Sync {
    fn check<'a>(
        &'a self,
        sysid: Sysid,
        mission: &'a OrderedMission,
    ) -> BoxFuture<'a, Result<(), GateRefusal>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct GateRefusal {
    pub code: &'static str,
    pub params: Params,
}

/// At start, before the routes serve: every row a previous run left `sending` becomes
/// `interrupted`.
pub async fn mark_interrupted(store: &Store) -> Result<(), StoreError> {
    store
        .write(Durability::Critical, |tx| {
            tx.execute(
                "UPDATE mission_uploads SET outcome = 'interrupted' WHERE outcome = 'sending'",
                [],
            )?;
            Ok(())
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// The record.

/// One upload as `GET /vehicles/{sysid}/mission/uploads` lists it and the upload answers it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct MissionUploadRecord {
    pub id: i64,
    pub sysid: u8,
    pub library_key: String,
    pub revision: u32,
    pub lane_id: Option<String>,
    /// The user name of who uploaded.
    pub actor: String,
    /// Unix milliseconds.
    pub started_at_ms: i64,
    /// Unix milliseconds. `null` while `sending` or `interrupted`.
    pub finished_at_ms: Option<i64>,
    pub outcome: UploadOutcome,
    pub firmware: FirmwareName,
    pub firmware_version: String,
    pub home: RecordedHome,
    /// The logical items, every altitude above home, before the firmware's codec.
    pub items: Vec<UploadedItem>,
    /// The MISSION_ITEM_INT items the vehicle is sent, in their order.
    pub wire: Vec<UploadedItem>,
    /// The airspace judgement as the audit keeps it.
    #[schema(value_type = Object)]
    pub airspace: Value,
    /// The altitude limit judgement as the audit keeps it.
    #[schema(value_type = Object)]
    pub altitude: Value,
    pub safety: SafetyApplied,
    /// Warnings of the expansion and of terrain following, such as `home_amsl_disagrees`.
    pub warnings: Vec<PlanIssue>,
    /// The last finished verify of this row. It speaks only for this row: whether the vehicle's
    /// mission is confirmed is the `last_verify` of its newest row a verify compares with.
    pub last_verify: Option<LastVerify>,
    /// Unix milliseconds of the first ACCEPTED mission clear after this upload. `null` while the
    /// mission may still be on board.
    pub cleared_at_ms: Option<i64>,
    /// The newest rehearsal result of the same revision, lane and vehicle.
    pub rehearsal: UploadRehearsal,
    /// One capture manifest per world capture the lane flies, in flight order (MIS-34). The
    /// sortie archive carries them to Studio.
    pub capture: Vec<CaptureManifest>,
    /// Which patrol point and lap each item of `wire` belongs to (MIS-40). Empty without a
    /// patrol.
    pub patrol_map: PatrolMap,
}

/// The newest rehearsal with a result (`passed` or `failed`) of an upload's revision, lane and
/// vehicle, as the upload record carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct UploadRehearsal {
    pub state: RehearsedState,
    /// `null` when `none`.
    pub rehearsal_id: Option<RehearsalId>,
    /// The operator acknowledged a `failed` rehearsal. Always false otherwise.
    pub acknowledged: bool,
}

impl UploadRehearsal {
    /// What a record before rehearsals carries.
    fn none() -> UploadRehearsal {
        UploadRehearsal {
            state: RehearsedState::None,
            rehearsal_id: None,
            acknowledged: false,
        }
    }

    /// The record's rehearsal, or 409 `rehearsal_failed` for a failure the operator did not
    /// acknowledge.
    fn judge(newest: Option<RehearsedResult>, ack: bool) -> Result<UploadRehearsal, UploadError> {
        match newest {
            None => Ok(UploadRehearsal::none()),
            Some(RehearsedResult { id, passed: true }) => Ok(UploadRehearsal {
                state: RehearsedState::Passed,
                rehearsal_id: Some(id),
                acknowledged: false,
            }),
            Some(RehearsedResult { id, passed: false }) if ack => Ok(UploadRehearsal {
                state: RehearsedState::Failed,
                rehearsal_id: Some(id),
                acknowledged: true,
            }),
            Some(RehearsedResult { id, passed: false }) => {
                Err(UploadError::RehearsalFailed { rehearsal_id: id })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RehearsedState {
    None,
    Passed,
    Failed,
}

/// `sending`: the transfer began and its result is not recorded. `interrupted`: a previous run
/// left it `sending`, so neither the result nor the vehicle's mission is known.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UploadOutcome {
    Sending,
    Uploaded,
    Failed {
        code: String,
        onboard: UploadOnboard,
    },
    Interrupted,
}

/// What the vehicle may hold after a failed upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UploadOnboard {
    Untouched,
    Unknown,
}

impl From<Onboard> for UploadOnboard {
    fn from(onboard: Onboard) -> UploadOnboard {
        match onboard {
            Onboard::Untouched => UploadOnboard::Untouched,
            Onboard::Unknown => UploadOnboard::Unknown,
        }
    }
}

/// The vehicle's home the mission was judged and made relative to.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RecordedHome {
    pub position: PlanPoint,
    /// The terrain under home, above sea level.
    pub ground_amsl_m: f64,
    /// Always 0: the vehicle is taken to stand on the ground.
    pub above_ground_m: f64,
    /// What the vehicle reported, for information only.
    pub reported_amsl_m: f64,
    /// Unix milliseconds.
    pub received_at_ms: i64,
}

/// One MISSION_ITEM_INT. `frame` and `command` are MAVLink numbers; `seq` is the item's place in
/// its list. A parameter that is not a number (NaN, "leave as is") is `null`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct UploadedItem {
    pub seq: u32,
    pub frame: u32,
    pub command: u32,
    pub current: u8,
    pub autocontinue: u8,
    pub param1: Option<f64>,
    pub param2: Option<f64>,
    pub param3: Option<f64>,
    pub param4: Option<f64>,
    pub x: i32,
    pub y: i32,
    pub z: Option<f64>,
}

pub(crate) fn uploaded_items(items: &[WireItem]) -> Vec<UploadedItem> {
    items
        .iter()
        .enumerate()
        .map(|(seq, item)| uploaded_item(seq as u32, item))
        .collect()
}

fn uploaded_item(seq: u32, item: &WireItem) -> UploadedItem {
    let number = |value: f32| (!value.is_nan()).then_some(f64::from(value));
    UploadedItem {
        seq,
        frame: item.frame as u32,
        command: item.command as u32,
        current: item.current,
        autocontinue: item.autocontinue,
        param1: number(item.params[0]),
        param2: number(item.params[1]),
        param3: number(item.params[2]),
        param4: number(item.params[3]),
        x: item.x,
        y: item.y,
        z: number(item.z),
    }
}

/// The columns a record is read back from. A response and the list build it the same way.
struct Row {
    id: i64,
    outcome: String,
    failure_json: Option<String>,
    finished_at_ms: Option<i64>,
    record_json: String,
    wire_json: String,
    cleared_at_ms: Option<i64>,
    last_verify_json: Option<String>,
}

impl Row {
    const COLUMNS: &str = "id, outcome, failure_json, finished_at_ms, record_json, wire_json, cleared_at_ms, \
         last_verify_json";

    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
        Ok(Row {
            id: row.get(0)?,
            outcome: row.get(1)?,
            failure_json: row.get(2)?,
            finished_at_ms: row.get(3)?,
            record_json: row.get(4)?,
            wire_json: row.get(5)?,
            cleared_at_ms: row.get(6)?,
            last_verify_json: row.get(7)?,
        })
    }

    /// A failure that left the vehicle's mission as it was, so the vehicle cannot hold this row.
    fn untouched_failure(&self) -> Result<bool, StoreError> {
        if self.outcome != "failed" {
            return Ok(false);
        }
        let failure: Map<String, Value> =
            serde_json::from_str(self.failure_json.as_deref().unwrap_or("{}")).map_err(corrupt)?;
        Ok(failure.get("onboard") == Some(&json!(UploadOnboard::Untouched)))
    }

    fn record(self) -> Result<Value, StoreError> {
        let mut record: Map<String, Value> =
            serde_json::from_str(&self.record_json).map_err(corrupt)?;
        let mut outcome = Map::new();
        outcome.insert("state".to_owned(), Value::String(self.outcome));
        if let Some(failure) = self.failure_json {
            let failure: Map<String, Value> = serde_json::from_str(&failure).map_err(corrupt)?;
            outcome.extend(failure);
        }
        record
            .entry("rehearsal")
            .or_insert_with(|| json!(UploadRehearsal::none()));
        record.insert("id".to_owned(), json!(self.id));
        record.insert("finished_at_ms".to_owned(), json!(self.finished_at_ms));
        record.insert("cleared_at_ms".to_owned(), json!(self.cleared_at_ms));
        record.entry("capture").or_insert_with(|| json!([]));
        record
            .entry("patrol_map")
            .or_insert_with(|| json!(PatrolMap::default()));
        record.insert("outcome".to_owned(), Value::Object(outcome));
        record.insert(
            "wire".to_owned(),
            serde_json::from_str(&self.wire_json).map_err(corrupt)?,
        );
        let last_verify = match self.last_verify_json {
            Some(text) => serde_json::from_str(&text).map_err(corrupt)?,
            None => Value::Null,
        };
        record.insert("last_verify".to_owned(), last_verify);
        Ok(Value::Object(record))
    }
}

/// The vehicle's uploads, newest first.
pub(crate) async fn list(
    store: &Store,
    sysid: Sysid,
    limit: u32,
) -> Result<Vec<Value>, StoreError> {
    let sysid = i64::from(sysid.get());
    store
        .read(move |conn| {
            let mut statement = conn.prepare_cached(&format!(
                "SELECT {} FROM mission_uploads WHERE sysid = ?1 ORDER BY id DESC LIMIT ?2",
                Row::COLUMNS
            ))?;
            let rows = statement
                .query_map(params![sysid, limit], Row::read)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(Row::record).collect()
        })
        .await
}

/// The mission a vehicle held when it armed, as this GCS's upload records tell it.
#[derive(Debug, Clone, PartialEq)]
pub enum MissionAtArm {
    /// The newest upload that started before the arm and changed the vehicle's mission.
    Uploaded(HeldUpload),
    /// No upload of this GCS changed the vehicle's mission before the arm, or a mission clear
    /// before the arm removed it.
    NoUpload,
    /// The newest such upload may have changed the mission, but nobody knows to what: it is still
    /// `sending`, `interrupted`, failed leaving the mission unknown, or finished after the arm.
    Unknown,
}

/// An `uploaded` record, as the plan a sortie flew names it.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldUpload {
    pub id: i64,
    pub library_key: String,
    pub revision: u32,
    pub firmware: FirmwareName,
    /// Unix milliseconds.
    pub finished_at_ms: i64,
    /// What the vehicle was sent, in its order.
    pub wire: Vec<UploadedItem>,
}

/// What [`list`]'s records say `sysid` held when it armed at `armed_at_ms` (Unix milliseconds).
/// A failed upload that left the mission untouched is passed over for the one before it. A mission
/// clear marks every earlier row, so a row cleared by the arm means none of them was on board.
pub async fn mission_at_arm(
    store: &Store,
    sysid: Sysid,
    armed_at_ms: i64,
) -> Result<MissionAtArm, StoreError> {
    let sysid = i64::from(sysid.get());
    store
        .read(move |conn| {
            let mut statement = conn.prepare_cached(
                "SELECT id, library_key, revision, outcome, \
                 json_extract(failure_json, '$.onboard'), finished_at_ms, \
                 json_extract(record_json, '$.firmware'), wire_json, cleared_at_ms \
                 FROM mission_uploads WHERE sysid = ?1 AND started_at_ms <= ?2 ORDER BY id DESC",
            )?;
            let mut rows = statement.query(params![sysid, armed_at_ms])?;
            while let Some(row) = rows.next()? {
                let cleared: Option<i64> = row.get(8)?;
                if cleared.is_some_and(|cleared| cleared <= armed_at_ms) {
                    return Ok(MissionAtArm::NoUpload);
                }
                let outcome: String = row.get(3)?;
                let onboard: Option<String> = row.get(4)?;
                let finished: Option<i64> = row.get(5)?;
                match (outcome.as_str(), onboard.as_deref(), finished) {
                    ("failed", Some("untouched"), _) => continue,
                    ("uploaded", _, Some(finished)) if finished <= armed_at_ms => {
                        let firmware: Option<String> = row.get(6)?;
                        let wire: String = row.get(7)?;
                        return Ok(MissionAtArm::Uploaded(HeldUpload {
                            id: row.get(0)?,
                            library_key: row.get(1)?,
                            revision: row.get(2)?,
                            firmware: serde_json::from_value(Value::from(firmware))
                                .map_err(corrupt)?,
                            finished_at_ms: finished,
                            wire: serde_json::from_str(&wire).map_err(corrupt)?,
                        }));
                    }
                    _ => return Ok(MissionAtArm::Unknown),
                }
            }
            Ok(MissionAtArm::NoUpload)
        })
        .await
}

/// The capture manifests upload `id` carries, in flight order (MIS-34), as the field analyser
/// reads a landed sortie's capture (G6-20). Empty for a record of no world capture, and `None` for
/// no such record.
pub async fn upload_capture(
    store: &Store,
    id: i64,
) -> Result<Option<Vec<CaptureManifest>>, StoreError> {
    store
        .read(move |conn| {
            let capture: Option<Option<String>> = conn
                .query_row(
                    "SELECT json_extract(record_json, '$.capture') FROM mission_uploads \
                     WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;
            capture
                .map(|capture| {
                    capture.map_or(Ok(Vec::new()), |text| {
                        serde_json::from_str(&text).map_err(corrupt)
                    })
                })
                .transpose()
        })
        .await
}

/// One `uploaded` record of a patrol route, as the patrol runs read it (G6-16).
#[derive(Debug, Clone, PartialEq)]
pub struct PatrolUpload {
    pub id: i64,
    pub sysid: Sysid,
    pub revision: u32,
    /// Unix milliseconds.
    pub finished_at_ms: i64,
    /// Unix milliseconds at which the vehicle stopped holding it: the start of the vehicle's next
    /// row that is not a failure leaving the mission untouched, or the clear that marked it,
    /// whichever is earlier. `None` while it may still be on board.
    pub until_ms: Option<i64>,
    pub map: PatrolMap,
}

/// The `uploaded` records of `key` with a non-empty patrol map, newest first.
pub async fn patrol_uploads(
    store: &Store,
    key: &MissionKey,
) -> Result<Vec<PatrolUpload>, StoreError> {
    let key = key.as_str().to_owned();
    store
        .read(move |conn| {
            let mut statement = conn.prepare_cached(
                "SELECT u.id, u.sysid, u.revision, u.finished_at_ms, u.cleared_at_ms, \
                 (SELECT n.started_at_ms FROM mission_uploads n \
                  WHERE n.sysid = u.sysid AND n.id > u.id \
                  AND NOT (n.outcome = 'failed' \
                      AND json_extract(n.failure_json, '$.onboard') IS 'untouched') \
                  ORDER BY n.id LIMIT 1), \
                 json_extract(u.record_json, '$.patrol_map') \
                 FROM mission_uploads u \
                 WHERE u.library_key = ?1 AND u.outcome = 'uploaded' \
                 AND u.finished_at_ms IS NOT NULL ORDER BY u.id DESC",
            )?;
            let mut rows = statement.query(params![key])?;
            let mut uploads = Vec::new();
            while let Some(row) = rows.next()? {
                let Some(map) = row.get::<_, Option<String>>(6)? else {
                    continue;
                };
                let map: PatrolMap = serde_json::from_str(&map).map_err(corrupt)?;
                if map.entries.is_empty() {
                    continue;
                }
                let sysid = Sysid::new(row.get(1)?).ok_or_else(|| {
                    StoreError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(1, 0))
                })?;
                let cleared: Option<i64> = row.get(4)?;
                let next: Option<i64> = row.get(5)?;
                uploads.push(PatrolUpload {
                    id: row.get(0)?,
                    sysid,
                    revision: row.get(2)?,
                    finished_at_ms: row.get(3)?,
                    until_ms: [cleared, next].into_iter().flatten().min(),
                    map,
                });
            }
            Ok(uploads)
        })
        .await
}

/// One `uploaded` record of a mission key and the time its vehicle held it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadWindow {
    pub id: i64,
    pub sysid: Sysid,
    pub revision: u32,
    /// Unix milliseconds.
    pub finished_at_ms: i64,
    /// As [`PatrolUpload::until_ms`].
    pub until_ms: Option<i64>,
}

/// The `uploaded` records of `key` at every revision, with or without a patrol map, newest first:
/// [`patrol_uploads`] without the map, inside a read the caller already holds. A reinspection
/// flight of an edited mission flew a later revision of the same key (G6-09, A1).
pub fn uploads_of(
    conn: &rusqlite::Connection,
    key: &MissionKey,
) -> Result<Vec<UploadWindow>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT u.id, u.sysid, u.revision, u.finished_at_ms, u.cleared_at_ms, \
         (SELECT n.started_at_ms FROM mission_uploads n \
          WHERE n.sysid = u.sysid AND n.id > u.id \
          AND NOT (n.outcome = 'failed' \
              AND json_extract(n.failure_json, '$.onboard') IS 'untouched') \
          ORDER BY n.id LIMIT 1) \
         FROM mission_uploads u \
         WHERE u.library_key = ?1 AND u.outcome = 'uploaded' \
         AND u.finished_at_ms IS NOT NULL ORDER BY u.id DESC",
    )?;
    let mut rows = statement.query(params![key.as_str()])?;
    let mut windows = Vec::new();
    while let Some(row) = rows.next()? {
        let sysid = Sysid::new(row.get(1)?)
            .ok_or_else(|| StoreError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(1, 0)))?;
        let cleared: Option<i64> = row.get(4)?;
        let next: Option<i64> = row.get(5)?;
        windows.push(UploadWindow {
            id: row.get(0)?,
            sysid,
            revision: row.get(2)?,
            finished_at_ms: row.get(3)?,
            until_ms: [cleared, next].into_iter().flatten().min(),
        });
    }
    Ok(windows)
}

fn corrupt(error: serde_json::Error) -> StoreError {
    StoreError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(error),
    ))
}

async fn read_back(store: &Store, id: i64) -> Result<Value, StoreError> {
    store
        .read(move |conn| {
            let row = conn
                .query_row(
                    &format!("SELECT {} FROM mission_uploads WHERE id = ?1", Row::COLUMNS),
                    [id],
                    Row::read,
                )
                .optional()?;
            row.ok_or(StoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?
                .record()
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// Refusals.

/// Why an upload refused or failed, beyond the refusals of the checks it runs.
#[derive(Debug, Clone, PartialEq)]
pub enum UploadError {
    UnknownVehicle,
    Link(LinkUnavailable),
    ProfileUnresolved,
    VehicleUnsupported {
        mav_type: u8,
    },
    /// `Yes` or `Unknown`.
    Airborne(Airborne),
    Busy,
    /// The newest rehearsal of the revision, lane and vehicle failed and the operator did not
    /// acknowledge it.
    RehearsalFailed {
        rehearsal_id: RehearsalId,
    },
    InvalidPermit {
        field: &'static str,
        reason: &'static str,
    },
    HomeUnknown {
        reason: &'static str,
    },
    Gate(GateRefusal),
    /// Terrain following or the return checks refused.
    Judged(Vec<PlanIssue>),
    Codec(CodecError),
    LimitUnknown,
    EpochChanged,
    Storage,
    Transfer(MissionError),
    /// The mission went out and its result could not be recorded.
    RecordFailed {
        upload_id: i64,
    },
    /// A failure after the `sending` row whose outcome could not be recorded either.
    Unrecorded {
        error: Box<UploadError>,
        upload_id: i64,
    },
    /// The mission clear was ACCEPTED and neither its mark nor its audit could be recorded.
    ClearedUnrecorded,
    /// A failed mission clear whose audit could not be recorded either.
    ClearUnrecorded {
        error: Box<UploadError>,
    },
    /// The mission is a reshoot of `request`, and not the revision an operator approved for this
    /// vehicle (G4-34): `reason` is `not_from_approval`, `revision_changed` or `other_vehicle`.
    ReshootNotApproved {
        request: String,
        reason: &'static str,
    },
    /// A reshoot mission takes no airspace permit: a target dropped for airspace never flies
    /// through one.
    ReshootAirspacePermitRefused {
        request: String,
    },
}

/// The issues that refuse with their own code, in the order the first one found names the
/// refusal: unknown ground before any clearance (I3).
const JUDGED: [(PlanIssueCode, &str); 5] = [
    (PlanIssueCode::HomeUnknown, "home_unknown"),
    (PlanIssueCode::TerrainUnknown, "terrain_unknown"),
    (PlanIssueCode::TerrainClearance, "terrain_clearance"),
    (PlanIssueCode::RtlBelowTerrain, "rtl_below_terrain"),
    (PlanIssueCode::RtlLeavesFence, "rtl_leaves_fence"),
];

/// The first issue by [`JUDGED`] order and its code, when every issue is one of them.
fn judged(issues: &[PlanIssue]) -> Option<(&PlanIssue, &'static str)> {
    let known = |issue: &PlanIssue| JUDGED.iter().any(|(code, _)| *code == issue.code);
    if issues.is_empty() || !issues.iter().all(known) {
        return None;
    }
    JUDGED.iter().find_map(|(code, name)| {
        issues
            .iter()
            .find(|issue| issue.code == *code)
            .map(|issue| (issue, *name))
    })
}

impl DomainError for UploadError {
    fn code(&self) -> &'static str {
        match self {
            Self::UnknownVehicle => "unknown_vehicle",
            Self::Link(reason) => link_code(*reason),
            Self::ProfileUnresolved => "profile_unresolved",
            Self::VehicleUnsupported { .. } => "vehicle_unsupported",
            Self::Airborne(_) => "vehicle_airborne",
            Self::Busy | Self::Transfer(MissionError::Busy) => "mission_busy",
            Self::RehearsalFailed { .. } => "rehearsal_failed",
            Self::InvalidPermit { .. } => "invalid_permit",
            Self::HomeUnknown { .. } => "home_unknown",
            Self::Gate(refusal) => refusal.code,
            Self::Judged(issues) => judged(issues).map_or("invalid_mission", |(_, code)| code),
            Self::Codec(error) | Self::Transfer(MissionError::Codec(error)) => error.code(),
            Self::LimitUnknown => "altitude_limit_unknown",
            Self::EpochChanged => "link_epoch_changed",
            Self::Storage => "storage_unavailable",
            Self::Transfer(MissionError::LinkUnavailable { reason, .. }) => link_code(*reason),
            Self::Transfer(MissionError::NoResponse { .. }) => "mission_no_response",
            Self::Transfer(MissionError::Rejected { .. }) => "mission_rejected",
            Self::Transfer(MissionError::IncompleteAck { .. }) => "mission_incomplete_ack",
            Self::RecordFailed { .. } | Self::ClearedUnrecorded => "record_failed",
            Self::Unrecorded { error, .. } | Self::ClearUnrecorded { error } => error.code(),
            Self::ReshootNotApproved { .. } => "reshoot_not_approved",
            Self::ReshootAirspacePermitRefused { .. } => "reshoot_airspace_permit_refused",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::UnknownVehicle => StatusCode::NOT_FOUND,
            Self::Link(reason) | Self::Transfer(MissionError::LinkUnavailable { reason, .. }) => {
                match reason {
                    LinkUnavailable::NoRoute | LinkUnavailable::Congested => {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                    _ => StatusCode::CONFLICT,
                }
            }
            Self::ProfileUnresolved
            | Self::VehicleUnsupported { .. }
            | Self::InvalidPermit { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Judged(issues) if judged(issues).is_none() => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Codec(error) | Self::Transfer(MissionError::Codec(error)) => match error {
                CodecError::Unverified { .. } => StatusCode::CONFLICT,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            },
            Self::LimitUnknown | Self::Storage => StatusCode::SERVICE_UNAVAILABLE,
            Self::Transfer(MissionError::NoResponse { .. }) => StatusCode::GATEWAY_TIMEOUT,
            Self::Transfer(MissionError::Rejected { .. } | MissionError::IncompleteAck { .. }) => {
                StatusCode::BAD_GATEWAY
            }
            Self::RecordFailed { .. } | Self::ClearedUnrecorded => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::Unrecorded { error, .. } | Self::ClearUnrecorded { error } => error.status(),
            Self::Airborne(_)
            | Self::Busy
            | Self::RehearsalFailed { .. }
            | Self::HomeUnknown { .. }
            | Self::Gate(_)
            | Self::Judged(_)
            | Self::EpochChanged
            | Self::Transfer(MissionError::Busy)
            | Self::ReshootNotApproved { .. }
            | Self::ReshootAirspacePermitRefused { .. } => StatusCode::CONFLICT,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        let mut put = |name: &str, value: Value| {
            params.insert(name.to_owned(), value);
        };
        match self {
            Self::VehicleUnsupported { mav_type }
            | Self::Codec(CodecError::VehicleUnsupported { mav_type }) => {
                put("mav_type", json!(mav_type));
            }
            Self::Airborne(airborne) => put(
                "state",
                json!(match airborne {
                    Airborne::Yes => "airborne",
                    Airborne::No | Airborne::Unknown => "unknown",
                }),
            ),
            Self::InvalidPermit { field, reason } => {
                put("field", json!(field));
                put("reason", json!(reason));
            }
            Self::HomeUnknown { reason } => put("reason", json!(reason)),
            Self::RehearsalFailed { rehearsal_id } => put("rehearsal_id", json!(rehearsal_id)),
            Self::Gate(refusal) => params.clone_from(&refusal.params),
            Self::Judged(issues) => {
                if let Some((issue, _)) = judged(issues) {
                    params.extend(issue.params.clone());
                }
                params.insert("issues".to_owned(), json!(issues));
            }
            Self::Codec(CodecError::Unverified { version }) => {
                put("version", json!(version.map(version_text)));
            }
            Self::Codec(CodecError::ZeroPosition { at })
            | Self::Transfer(MissionError::Codec(CodecError::ZeroPosition { at })) => {
                put("at", json!(at));
            }
            Self::Transfer(error) => {
                if let MissionError::Rejected { result, .. } = error {
                    put("result", json!(format!("{result:?}")));
                }
                put("onboard", json!(UploadOnboard::from(error.onboard())));
            }
            Self::RecordFailed { upload_id } => put("upload_id", json!(upload_id)),
            Self::Unrecorded { error, upload_id } => {
                params = error.params();
                params.insert("upload_id".to_owned(), json!(upload_id));
                params.insert("record_failed".to_owned(), json!(true));
            }
            Self::ClearedUnrecorded => put("cleared", json!(true)),
            Self::ClearUnrecorded { error } => {
                params = error.params();
                params.insert("record_failed".to_owned(), json!(true));
            }
            Self::ReshootNotApproved { request, reason } => {
                put("request", json!(request));
                put("reason", json!(reason));
            }
            Self::ReshootAirspacePermitRefused { request } => put("request", json!(request)),
            _ => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "postgres_mission_upload_store_record_invalid_upload",
            "postgres_mission_upload_store_record_invalid_upload_2",
            "vehicle_missions_capture_refusal_capture_trigger_unconfigured",
            "vehicle_missions_capture_refusal_capture_trigger_unreadable",
            "vehicle_missions_capture_refusal_capture_unsupported",
            "vehicle_missions_mission_codec_for_profile_unresolved",
            "vehicle_missions_survey_camera_refusal_survey_camera_mismatch",
            "vehicle_missions_upload_vehicle_mission_unknown_vehicle",
            "errors_command_mission_busy",
            "errors_command_mission_rejected",
            "mavlink_mission_codec_codec_for_firmware_codec_unknown_firmware",
            "mavlink_mission_codec_decode_codec_bad_home",
            "mavlink_mission_codec_decode_codec_bad_home_2",
            "mavlink_mission_codec_decode_codec_bad_jump",
            "mavlink_mission_codec_decode_codec_bad_wire_seq",
            "mavlink_mission_codec_decode_codec_unverified",
            "mavlink_mission_codec_decode_codec_unverified_2",
            "mavlink_mission_codec_encode_codec_bad_jump",
            "mavlink_mission_codec_encode_codec_unverified",
            "mavlink_mission_codec_encode_codec_unverified_2",
            "mavlink_mission_session_upload_mission_bad_seq",
            "mavlink_mission_session_upload_mission_partial_ack",
            "vehicle_mission_profile_resolve_profile_profile_unsupported_autopilot",
            // Answered as `mission_no_response`.
            "errors_command_mission_timeout",
            // The vehicle's MAV_MISSION result arrives as `mission_rejected` with `result`.
            "errors_command_mission_cancelled",
            "errors_command_mission_denied",
            "errors_command_mission_invalid",
            "errors_command_mission_invalid_param",
            "errors_command_mission_invalid_sequence",
            "errors_command_mission_no_space",
            "errors_command_mission_unsupported_command",
            "errors_command_mission_unsupported_frame",
        ]
    }
}

fn version_text(version: FirmwareVersion) -> String {
    format!("{}.{}.{}", version.major, version.minor, version.patch)
}

impl From<StateRefusal> for UploadError {
    fn from(refusal: StateRefusal) -> UploadError {
        match refusal {
            StateRefusal::UnknownVehicle => UploadError::UnknownVehicle,
            StateRefusal::Link(reason) => UploadError::Link(reason),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The upload slot.

/// One upload per vehicle at a time. A second is refused at once (spec A-17 decision). Cheap to
/// clone; clones share the slots.
#[derive(Clone, Default)]
pub(crate) struct UploadSlots(Arc<Mutex<HashSet<Sysid>>>);

/// The vehicle's slot, held until dropped.
pub(crate) struct UploadSlot {
    slots: UploadSlots,
    sysid: Sysid,
}

impl UploadSlots {
    pub(crate) fn take(&self, sysid: Sysid) -> Option<UploadSlot> {
        let mut taken = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        taken.insert(sysid).then(|| UploadSlot {
            slots: self.clone(),
            sysid,
        })
    }
}

impl Drop for UploadSlot {
    fn drop(&mut self) {
        let mut taken = self.slots.0.lock().unwrap_or_else(PoisonError::into_inner);
        taken.remove(&self.sysid);
    }
}

// ---------------------------------------------------------------------------------------------
// The pipeline.

/// One upload as the route parsed it.
pub(crate) struct UploadOrder {
    pub sysid: Sysid,
    pub actor: Actor,
    pub key: MissionKey,
    pub revision: u32,
    pub lane_id: Option<String>,
    pub airspace_permit: Option<Permit>,
    pub airspace_unverified_ack: bool,
    pub altitude_permit: Option<Permit>,
    pub choice: OperatorChoice,
    pub acks: Vec<AckWarning>,
    pub rehearsal_failed_ack: bool,
}

const UPLOAD: EventKind = EventKind::setting("ops.mission.upload");
/// An upload after a failed rehearsal the operator acknowledged.
const REHEARSAL_OVERRIDE: EventKind = EventKind::setting("ops.mission.rehearsal_override");

/// The vehicle's firmware, once its profile resolved to a supported one.
pub(crate) fn resolved_firmware(state: &UploadState) -> Result<Firmware, UploadError> {
    match state.profile {
        Profile::Unresolved => Err(UploadError::ProfileUnresolved),
        Profile::Unsupported { mav_type } => Err(UploadError::VehicleUnsupported { mav_type }),
        Profile::Resolved { firmware } => Ok(firmware),
    }
}

/// A plan lane expanded against the vehicle's own home, before any gate.
pub(crate) struct Ordered {
    pub home: HomeReading,
    pub ground: HomeGround,
    pub ordered: OrderedMission,
    /// The plan check's warnings.
    pub warnings: Vec<PlanIssue>,
    /// The registered fences the plan check read. Always loaded.
    pub registered: PlanFences,
    /// Terrain following as the flight's world captures ask it.
    pub follow: FollowConfig,
}

/// The vehicle's next home ([`HOME_WAIT`]), the ground under it, the registered fences, the plan
/// check of `lane` from that home, and the expansion: every step of the upload before its gate.
pub(crate) async fn ordered_for_vehicle(
    api: &UploadApi,
    sysid: Sysid,
    state: &UploadState,
    plan: &MissionPlan,
    lane: Option<&str>,
) -> Result<Ordered, ApiError> {
    let firmware = resolved_firmware(state)?;
    let home = match tokio::time::timeout(HOME_WAIT, api.vehicle.next_home(sysid)).await {
        Err(_) => return Err(UploadError::HomeUnknown { reason: "no_home" }.into()),
        Ok(Err(HomeFault::EpochChanged)) => {
            return Err(UploadError::HomeUnknown {
                reason: "epoch_changed",
            }
            .into());
        }
        Ok(Err(HomeFault::IdentityUntrusted)) => {
            return Err(UploadError::HomeUnknown {
                reason: "identity_untrusted",
            }
            .into());
        }
        Ok(Ok(home)) if home.epoch != state.epoch => {
            return Err(UploadError::HomeUnknown {
                reason: "epoch_changed",
            }
            .into());
        }
        Ok(Ok(home)) => home,
    };
    let source = HomeSource::VehicleHome {
        at: home.at,
        reported_amsl_m: home.reported_amsl_m,
    };
    let ground = home_ground(&api.terrain, home.position, 0.0, source)
        .await
        .map_err(|issue| UploadError::Judged(vec![issue]))?;

    let registered = api.fences.plan_fences();
    if matches!(registered, PlanFences::NotLoaded) {
        return Err(LibraryError::FencesUnknown.into());
    }
    let checks = Checks {
        firmware: Some(firmware),
        launch: Some(home.position),
        fences: Some(&registered),
    };
    let issues = validate::for_lane(plan, lane, &checks);
    let warnings: Vec<PlanIssue> = issues
        .iter()
        .filter(|issue| issue.severity == IssueSeverity::Warning)
        .cloned()
        .collect();
    if issues.len() > warnings.len() {
        return Err(LibraryError::InvalidPlan(issues).into());
    }
    let ordered = expand(plan, firmware, lane, home.position).map_err(LibraryError::InvalidPlan)?;
    let follow =
        world_capture::follow_config(&plan.flight_order(lane.and_then(|id| plan.lane(id))));
    Ok(Ordered {
        home,
        ground,
        ordered,
        warnings,
        registered,
        follow,
    })
}

/// The mission as the vehicle is sent it.
pub(crate) struct Encoded {
    pub followed: Followed,
    /// Every altitude above home, before the firmware's codec.
    pub logical: Vec<WireItem>,
    /// What MISSION_ITEM_INT carries.
    pub wire: Vec<WireItem>,
}

/// Terrain following and the firmware's codec: the upload's steps after its gate.
pub(crate) async fn encode_for_vehicle(
    api: &UploadApi,
    state: &UploadState,
    ordered: &Ordered,
) -> Result<Encoded, UploadError> {
    let followed = follow(
        &ordered.ordered.items,
        &ordered.ground,
        &api.terrain,
        &ordered.follow,
    )
    .await
    .map_err(UploadError::Judged)?;
    let logical: Vec<WireItem> = followed.items.iter().map(|item| item.item).collect();
    let wire = MissionCodec::for_vehicle(state.profile, state.firmware_version)
        .and_then(|codec| codec.encode(&logical))
        .map_err(UploadError::Codec)?;
    Ok(Encoded {
        followed,
        logical,
        wire,
    })
}

/// Every step from the vehicle's state to the recorded result, in the order of the design (§3).
/// The caller holds the vehicle's [`UploadSlot`] and runs this to its end even when its own
/// caller leaves.
pub(crate) async fn upload(api: &UploadApi, order: UploadOrder) -> Result<Value, ApiError> {
    let sysid = order.sysid;
    let state = api
        .vehicle
        .state(sysid, Instant::now())
        .map_err(UploadError::from)?;
    let firmware = resolved_firmware(&state)?;
    if state.airborne != Airborne::No {
        return Err(UploadError::Airborne(state.airborne).into());
    }
    let plan = api
        .library
        .revision(order.key.clone(), order.revision)
        .await?
        .plan;
    let reshoot_permit = reshoot::upload_gate(
        &api.store,
        &order.key,
        order.revision,
        &plan,
        sysid,
        order.airspace_permit.is_some(),
    )
    .await?;
    let lane = order.lane_id.as_deref();
    let newest = newest_result(&api.store, &order.key, order.revision, lane, sysid)
        .await
        .map_err(|_| UploadError::Storage)?;
    let rehearsal = UploadRehearsal::judge(newest, order.rehearsal_failed_ack)?;

    let prepared = ordered_for_vehicle(api, sysid, &state, &plan, lane).await?;
    api.gate
        .check(sysid, &prepared.ordered)
        .await
        .map_err(UploadError::Gate)?;
    let Encoded {
        followed,
        logical,
        wire,
    } = encode_for_vehicle(api, &state, &prepared).await?;
    let Ordered {
        home,
        ground,
        mut warnings,
        ..
    } = prepared;
    warnings.extend(followed.warnings.iter().cloned());

    let flown = flown_items(&plan, lane);
    let flight = plan.flight_order(lane.and_then(|id| plan.lane(id)));
    let mut safety = prepare_safety(
        api.safety.as_ref(),
        &api.turns,
        sysid,
        &plan.safety,
        order.choice,
        Some(&flown),
        &plan_fences(&plan),
    )
    .await?;
    let path = ExpandedPath {
        start: Some(home.position),
        items: &followed.items,
        returns: ReturnTo::Read(&safety.effective.targets),
    };
    let max_age_days = api.spatial_host.max_age_days().await;
    let verdict = airspace::judge(&path, &api.spatial, max_age_days, now_ms())
        .await
        .map_err(|_| UploadError::Storage)?;
    let airspace = airspace::decide(
        &verdict,
        order.airspace_permit.as_ref(),
        order.airspace_unverified_ack,
        &order.actor,
        sysid.get(),
    )?;
    let found = judge_returns(&followed, &safety.effective, &api.terrain)
        .await
        .map_err(UploadError::Judged)?;
    warnings.extend(found);
    let capture = world_capture::manifests(&flight);
    warnings.extend(world_capture::upload_warnings(&capture, state.gps_fix));
    judge_return_fences(&followed, &mut safety).map_err(UploadError::Judged)?;

    let limit = api
        .limit
        .max_agl()
        .await
        .map_err(|_| UploadError::LimitUnknown)?;
    let policy = AltitudePolicy { limit };
    let altitude_verdict = policy
        .judge(&followed, &safety.effective, &api.terrain)
        .await?;
    let altitude = policy.decide(
        &altitude_verdict,
        order.altitude_permit.as_ref().or(reshoot_permit.as_ref()),
        &order.actor,
        sysid.get(),
    )?;

    let held = push_for_upload(
        Arc::clone(&api.safety),
        api.guard.clone(),
        api.store.clone(),
        api.cache.clone(),
        safety,
        order.acks,
        order.actor.clone(),
    )
    .await?;
    let applied = held.pushed().applied().clone();

    let record = MissionUploadRecord {
        id: 0,
        sysid: sysid.get(),
        library_key: order.key.as_str().to_owned(),
        revision: order.revision,
        lane_id: order.lane_id.clone(),
        actor: actor_name(&order.actor),
        started_at_ms: now_ms().unwrap_or_default(),
        finished_at_ms: None,
        outcome: UploadOutcome::Sending,
        firmware: FirmwareName::of(firmware),
        firmware_version: applied.firmware_version.clone(),
        home: RecordedHome {
            position: ground.position,
            ground_amsl_m: ground.ground_amsl_m,
            above_ground_m: ground.above_ground_m,
            reported_amsl_m: home.reported_amsl_m,
            received_at_ms: unix_ms(home.at.wall).unwrap_or_default(),
        },
        items: uploaded_items(&logical),
        wire: uploaded_items(&wire),
        airspace: airspace.to_json(),
        altitude: altitude.to_json(),
        safety: applied,
        warnings,
        rehearsal,
        cleared_at_ms: None,
        capture,
        patrol_map: patrol_map(&followed.items, firmware),
        last_verify: None,
    };
    let audits = Audits {
        actor: order.actor,
        sysid,
        library_key: record.library_key.clone(),
        revision: order.revision,
    };
    let overridden = record.rehearsal.acknowledged.then(|| {
        json!({
            "sysid": sysid.get(),
            "rehearsal_id": record.rehearsal.rehearsal_id,
            "library_key": record.library_key,
            "revision": record.revision,
        })
    });
    let id = audits
        .start(&api.store, &record, move |tx, upload_id, actor, target| {
            airspace.audit(tx)?;
            altitude.audit(tx)?;
            if let Some(mut params) = overridden {
                params["upload_id"] = json!(upload_id);
                record_audit(tx, actor, REHEARSAL_OVERRIDE, target, &params)?;
            }
            Ok(())
        })
        .await?;
    api.vehicle.mission_recorded(sysid);

    // The last look before anything is sent: still on the ground, on the board that was judged.
    let last = match api.vehicle.state(sysid, Instant::now()) {
        Err(refusal) => Err(UploadError::from(refusal)),
        Ok(last) if last.airborne != Airborne::No => Err(UploadError::Airborne(last.airborne)),
        Ok(last)
            if last.epoch != state.epoch
                || last.firmware_version != state.firmware_version
                || record.safety.link_epoch != state.epoch.get() =>
        {
            Err(UploadError::EpochChanged)
        }
        Ok(_) => Ok(()),
    };
    let outcome = match last {
        Err(error) => {
            let failure = (error.code(), UploadOnboard::Untouched);
            Err(audits.fail(&api.store, id, failure, error).await)
        }
        Ok(()) => {
            let sent = api.vehicle.send_mission(sysid, &logical, &held).await;
            drop(held);
            match sent {
                Err(error) => {
                    let error = UploadError::Transfer(error);
                    let failure = (error.code(), UploadOnboard::from(error_onboard(&error)));
                    Err(audits.fail(&api.store, id, failure, error).await)
                }
                Ok(()) => audits
                    .finish(&api.store, id, "uploaded", None)
                    .await
                    .map_err(|()| UploadError::RecordFailed { upload_id: id }),
            }
        }
    };
    api.vehicle.mission_recorded(sysid);
    outcome?;
    Ok(read_back(&api.store, id)
        .await
        .map_err(|_| UploadError::RecordFailed { upload_id: id })?)
}

const CLEAR: EventKind = EventKind::setting("ops.mission.clear");

/// Clears the mission of a vehicle known to be on the ground (MIS-25), then records the result.
/// The caller holds the vehicle's [`UploadSlot`] and runs this to its end even when its own caller
/// leaves. Nothing is written between the verdict and the send.
pub(crate) async fn clear(api: &UploadApi, sysid: Sysid, actor: &Actor) -> Result<(), UploadError> {
    let state = api.vehicle.state(sysid, Instant::now())?;
    match state.profile {
        Profile::Unresolved => return Err(UploadError::ProfileUnresolved),
        Profile::Unsupported { mav_type } => {
            return Err(UploadError::VehicleUnsupported { mav_type });
        }
        Profile::Resolved { .. } => {}
    }
    if state.airborne != Airborne::No {
        return Err(UploadError::Airborne(state.airborne));
    }
    match api.vehicle.clear_mission(sysid).await {
        Ok(()) => {
            let recorded = record_clear(&api.store, actor, sysid, None).await;
            api.vehicle.mission_recorded(sysid);
            recorded.map_err(|()| UploadError::ClearedUnrecorded)
        }
        Err(error) => {
            let error = UploadError::Transfer(error);
            let failure = (error.code(), UploadOnboard::from(error_onboard(&error)));
            match record_clear(&api.store, actor, sysid, Some(failure)).await {
                Ok(()) => Err(error),
                Err(()) => Err(UploadError::ClearUnrecorded {
                    error: Box::new(error),
                }),
            }
        }
    }
}

/// The clear's audit row in one durable transaction with, after an ACCEPTED ACK (`failure` is
/// `None`), the mark on every upload row of the vehicle not marked yet. The audit's `upload_id`
/// is the newest of those rows, `null` when there is none.
async fn record_clear(
    store: &Store,
    actor: &Actor,
    sysid: Sysid,
    failure: Option<(&'static str, UploadOnboard)>,
) -> Result<(), ()> {
    let actor = actor.clone();
    let target = format!("/api/ops/v1/vehicles/{}/mission", sysid.get());
    let sysid = sysid.get();
    store
        .write(Durability::Critical, move |tx| {
            let upload_id: Option<i64> = tx.query_row(
                "SELECT max(id) FROM mission_uploads WHERE sysid = ?1 AND cleared_at_ms IS NULL",
                [i64::from(sysid)],
                |row| row.get(0),
            )?;
            let mut audit = json!({ "sysid": sysid, "upload_id": upload_id });
            match failure {
                None => {
                    tx.execute(
                        "UPDATE mission_uploads SET cleared_at_ms = ?2 \
                         WHERE sysid = ?1 AND cleared_at_ms IS NULL",
                        params![i64::from(sysid), now_ms().unwrap_or_default()],
                    )?;
                    audit["outcome"] = json!("cleared");
                }
                Some((code, onboard)) => {
                    audit["outcome"] = json!("failed");
                    audit["code"] = json!(code);
                    audit["onboard"] = json!(onboard);
                }
            }
            record_audit(tx, &actor, CLEAR, &target, &audit)?;
            Ok::<_, StoreError>(())
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, sysid, "mission clear not recorded");
        })
}

fn error_onboard(error: &UploadError) -> Onboard {
    match error {
        UploadError::Transfer(error) => error.onboard(),
        _ => Onboard::Untouched,
    }
}

/// What the vehicle flies of `plan`: head, `lane` and tail.
pub(crate) fn flown_items(plan: &MissionPlan, lane: Option<&str>) -> Vec<MissionItem> {
    plan.flight_order(lane.and_then(|id| plan.lane(id)))
        .into_iter()
        .map(|(_, step)| step.item.clone())
        .collect()
}

/// The plan's named fences, as the onboard fence would carry them.
pub(crate) fn plan_fences(plan: &MissionPlan) -> Vec<FenceName> {
    plan.fences
        .iter()
        .filter_map(|name| FenceName::new(name))
        .collect()
}

pub(crate) fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => username.clone(),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

fn unix_ms(at: SystemTime) -> Option<i64> {
    at.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
}

pub(crate) fn now_ms() -> Option<i64> {
    unix_ms(SystemTime::now())
}

/// The upload's own rows: the `sending` row with its start audit, and the outcome with its end
/// audit.
struct Audits {
    actor: Actor,
    sysid: Sysid,
    library_key: String,
    revision: u32,
}

impl Audits {
    fn params(&self, upload_id: i64, outcome: &str) -> Value {
        json!({
            "sysid": self.sysid.get(),
            "upload_id": upload_id,
            "library_key": self.library_key,
            "revision": self.revision,
            "outcome": outcome,
        })
    }

    fn target(&self) -> String {
        format!("/api/ops/v1/vehicles/{}/mission", self.sysid.get())
    }

    /// The `sending` row with its wire, the start audit and the approvals' audits, in one durable
    /// transaction before anything is sent (I5). Returns the row's id.
    async fn start(
        &self,
        store: &Store,
        record: &MissionUploadRecord,
        approvals: impl FnOnce(&rusqlite::Transaction<'_>, i64, &Actor, &str) -> rusqlite::Result<()>
        + Send
        + 'static,
    ) -> Result<i64, UploadError> {
        let Ok(Value::Object(mut body)) = serde_json::to_value(record) else {
            return Err(UploadError::Storage);
        };
        let wire = body.remove("wire").unwrap_or_default().to_string();
        for column in [
            "id",
            "outcome",
            "finished_at_ms",
            "cleared_at_ms",
            "last_verify",
        ] {
            body.remove(column);
        }
        let body = Value::Object(body).to_string();
        let columns = (
            i64::from(record.sysid),
            record.library_key.clone(),
            i64::from(record.revision),
            record.lane_id.clone(),
            record.actor.clone(),
            record.started_at_ms,
        );
        let actor = self.actor.clone();
        let target = self.target();
        let audits = Audits {
            actor: self.actor.clone(),
            sysid: self.sysid,
            library_key: self.library_key.clone(),
            revision: self.revision,
        };
        store
            .write(Durability::Critical, move |tx| {
                let (sysid, key, revision, lane, who, started) = columns;
                tx.execute(
                    "INSERT INTO mission_uploads (sysid, library_key, revision, lane_id, actor, \
                     started_at_ms, outcome, record_json, wire_json) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'sending', ?7, ?8)",
                    params![sysid, key, revision, lane, who, started, body, wire],
                )?;
                let id = tx.last_insert_rowid();
                approvals(tx, id, &actor, &target)?;
                record_audit(tx, &actor, UPLOAD, &target, &audits.params(id, "sending"))?;
                Ok::<_, StoreError>(id)
            })
            .await
            .map_err(|error| {
                tracing::error!(%error, "mission upload not recorded before the send");
                UploadError::Storage
            })
    }

    /// The outcome and the end audit. `failure` is the failed outcome's code and what the vehicle
    /// may hold.
    async fn finish(
        &self,
        store: &Store,
        id: i64,
        outcome: &'static str,
        failure: Option<(&'static str, UploadOnboard)>,
    ) -> Result<(), ()> {
        let failure = failure.map(|(code, onboard)| json!({ "code": code, "onboard": onboard }));
        let actor = self.actor.clone();
        let target = self.target();
        let params = self.params(id, outcome);
        store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "UPDATE mission_uploads SET outcome = ?2, failure_json = ?3, \
                     finished_at_ms = ?4 WHERE id = ?1",
                    params![
                        id,
                        outcome,
                        failure.map(|failure| failure.to_string()),
                        now_ms()
                    ],
                )?;
                record_audit(tx, &actor, UPLOAD, &target, &params)?;
                Ok::<_, StoreError>(())
            })
            .await
            .map_err(|error| {
                tracing::error!(%error, upload_id = id, "mission upload result not recorded");
            })
    }

    /// Records `error` as the row's failed outcome. A failed write keeps `error`'s code and status
    /// and says so (design §6).
    async fn fail(
        &self,
        store: &Store,
        id: i64,
        failure: (&'static str, UploadOnboard),
        error: UploadError,
    ) -> UploadError {
        match self.finish(store, id, "failed", Some(failure)).await {
            Ok(()) => error,
            Err(()) => UploadError::Unrecorded {
                error: Box::new(error),
                upload_id: id,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_from_before_rehearsals_says_none() {
        let row = Row {
            id: 7,
            outcome: "uploaded".to_owned(),
            failure_json: None,
            finished_at_ms: Some(2),
            cleared_at_ms: None,
            last_verify_json: None,
            record_json: r#"{"sysid":1}"#.to_owned(),
            wire_json: "[]".to_owned(),
        };
        let record = row.record().unwrap();
        assert_eq!(
            record["rehearsal"],
            json!({ "state": "none", "rehearsal_id": null, "acknowledged": false })
        );
    }

    #[test]
    fn only_an_unacknowledged_failure_refuses() {
        let id = RehearsalId::parse(&"a".repeat(32)).unwrap();
        let result = |passed| {
            Some(RehearsedResult {
                id: id.clone(),
                passed,
            })
        };
        assert_eq!(
            UploadRehearsal::judge(None, true).unwrap(),
            UploadRehearsal::none()
        );
        let passed = UploadRehearsal::judge(result(true), true).unwrap();
        assert_eq!(passed.state, RehearsedState::Passed);
        assert!(!passed.acknowledged, "an ack of a pass is ignored");
        assert!(matches!(
            UploadRehearsal::judge(result(false), false),
            Err(UploadError::RehearsalFailed { .. })
        ));
        let acknowledged = UploadRehearsal::judge(result(false), true).unwrap();
        assert_eq!(acknowledged.state, RehearsedState::Failed);
        assert!(acknowledged.acknowledged);
    }
}
