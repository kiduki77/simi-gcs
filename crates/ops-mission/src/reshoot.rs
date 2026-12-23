//! Reshoot requests (spec MIS-48): a request from the field analyser (G6-20), a file, or a paired
//! Studio (G5-19) becomes a plan of the targets that pass every vehicle-free check, and a mission
//! in the library only when an operator approves it. Nothing here uploads.
//!
//! [`reshoots`] gives two handles. [`ReshootIntake`] only takes requests in, so the in-process
//! callers that receive it cannot decide anything. [`ReshootDecisions`] plans, approves and
//! rejects, and only the operator routes ([`http`]) hold it.
//!
//! **Status.** A request is `received` when stored, `planned` once a plan could be made, and then
//! `approved` or `rejected`, never back. A plan needs the fence registry and the altitude limit;
//! while either is unknown the request stays `received` and cannot be decided (I3). The one
//! decision updates the row only from `planned`, in the transaction that stores its mission,
//! approval and audit row, so two decisions at once leave exactly one (I6).
//!
//! **Same id.** A request posted again under its id is the same request when its parsed value is
//! equal, whatever the key order or spacing; any other body under that id is refused and the
//! stored one kept.
//!
//! **Upload.** A mission is a reshoot when its plan holds a quality guided revisit or the library
//! row names the request it came from. Its upload must then be the approved revision, to the
//! approved vehicle, of the mission the approval stored, and carries no airspace permit (I1, I2,
//! I7). The approval's altitude number stands for the upload's own when the upload gives none
//! (I5).

pub mod http;
mod judge;

use std::sync::Arc;

use axum::http::StatusCode;
use ops_api::{AltitudeLimit, Permit, Sysid};
use serde::Serialize;
use serde_json::{Map, Value, json};
use simi_http::{Actor, DomainError, EventKind, Params, record_audit};
use simi_store::rusqlite::{self, OptionalExtension, Transaction, params};
use simi_store::{Durability, Store, StoreError};
use utoipa::ToSchema;
use world_api::ReshootRequestId;
use world_api::reshoot::{ParseError, ReshootRequest, TargetId, check};

use self::judge::{Unplannable, revisits};
use crate::buildings::BuildingData;
use crate::http::FenceSource;
use crate::library::{self, Library, LibraryError, MissionKey, updated_by};
use crate::plan::MissionPlan;
use crate::terrain::Terrain;
use crate::upload::UploadError;
use crate::validate::PlanIssue;
use crate::vworld::SpatialHost;
use crate::vworld::store::SpatialStore;

const APPROVE: EventKind = EventKind::setting("ops.mission.reshoot_approve");
const REJECT: EventKind = EventKind::setting("ops.mission.reshoot_reject");
/// Longest decision note, in characters.
pub const MAX_NOTE_CHARS: usize = 500;

/// The EGM2008 geoid: how far sea level lies above the WGS84 ellipsoid at a place.
pub trait Geoid: Send + Sync + 'static {
    /// `None` outside the model's coverage.
    fn undulation_m(&self, lat_deg: f64, lon_deg: f64) -> Option<f64>;
}

/// What intake judges targets against.
pub struct ReshootInputs {
    pub terrain: Terrain,
    pub buildings: Arc<dyn BuildingData>,
    pub spatial: SpatialStore,
    /// `map.airspace.max_age_days`.
    pub spatial_host: Arc<dyn SpatialHost>,
    pub fences: Arc<dyn FenceSource>,
    pub limit: Arc<dyn AltitudeLimit>,
    pub geoid: Arc<dyn Geoid>,
}

/// The store and inputs both handles share.
struct Requests {
    store: Store,
    inputs: ReshootInputs,
}

/// Takes requests in. Holds no library writer and no upload.
#[derive(Clone)]
pub struct ReshootIntake {
    requests: Arc<Requests>,
}

/// Plans, approves and rejects. Only the operator routes hold it.
#[derive(Clone)]
pub struct ReshootDecisions {
    requests: Arc<Requests>,
    library: Library,
}

pub fn reshoots(
    store: Store,
    inputs: ReshootInputs,
    library: Library,
) -> (ReshootIntake, ReshootDecisions) {
    let requests = Arc::new(Requests { store, inputs });
    (
        ReshootIntake {
            requests: Arc::clone(&requests),
        },
        ReshootDecisions { requests, library },
    )
}

/// How a request came in.
#[derive(Debug, Clone)]
pub enum Arrival {
    /// `POST /reshoot-requests` by an operator.
    File { actor: Actor },
    /// The paired Studio, by its service name.
    Studio { service: String },
    /// The field analyser in this process.
    Field,
}

impl Arrival {
    /// The `source` column: the arrival, and for a file or Studio who sent it.
    fn column(&self) -> String {
        match self {
            Arrival::File { actor } => format!("file:{}", updated_by(actor)),
            Arrival::Studio { service } => format!("studio:{service}"),
            Arrival::Field => "field".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReshootStatus {
    Received,
    Planned,
    Approved,
    Rejected,
}

impl ReshootStatus {
    fn as_str(self) -> &'static str {
        match self {
            ReshootStatus::Received => "received",
            ReshootStatus::Planned => "planned",
            ReshootStatus::Approved => "approved",
            ReshootStatus::Rejected => "rejected",
        }
    }

    fn parse(text: &str) -> Result<ReshootStatus, StoreError> {
        Ok(match text {
            "received" => ReshootStatus::Received,
            "planned" => ReshootStatus::Planned,
            "approved" => ReshootStatus::Approved,
            "rejected" => ReshootStatus::Rejected,
            _ => return Err(corrupt("reshoot_requests.status")),
        })
    }
}

/// A request as intake left it: `plan` when it could be planned.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Intake {
    pub id: ReshootRequestId,
    pub status: ReshootStatus,
    pub plan: Option<ReshootPlan>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ReshootPlan {
    pub request: ReshootRequestId,
    /// The kept targets in request order: a takeoff to the request's lowest height, one world
    /// capture step, a return to launch.
    pub mission: MissionPlan,
    pub kept: Vec<TargetId>,
    /// Kept targets above the altitude limit. Approving them needs an approval number.
    pub needs_altitude_approval: Vec<AltitudeFlag>,
    pub limit_m: u32,
    pub dropped: Vec<Dropped>,
    /// `airspace_unverified` with `params.reasons` when the kept airspace leaves the kept
    /// targets unchecked; the upload asks the operator to acknowledge it.
    pub issues: Vec<PlanIssue>,
}

/// A kept target above the altitude limit.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AltitudeFlag {
    pub target: TargetId,
    pub max_agl_m: f64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Dropped {
    pub target: TargetId,
    pub reason: DropReason,
    /// `transit_from` names the kept target a dropped transit leg starts from.
    #[schema(value_type = Object)]
    pub params: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    /// `reason`, `point`: unknown ground, or `geoid_out_of_coverage`.
    TerrainUnknown,
    /// `zones`: the blocking zones met.
    Airspace,
    /// `fence`, `code`.
    Fence,
    /// `reason`: `terrain`, `building` or `buildings_unknown`.
    Clearance,
    /// `limit`: `max_images`, `max_path_m`, `max_time_s` or `items`; or `reason`.
    OverBudget,
    /// `min_agl_m`, `max_agl_m`, `range_m`.
    AltitudeOutOfRange,
}

/// The operator's approval of a reshoot request.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ReshootApproval {
    pub request: ReshootRequestId,
    pub operator: String,
    /// Unix milliseconds.
    pub at: i64,
    pub sysid: u8,
    pub accepted: Vec<TargetId>,
    pub altitude_permit: Option<PermitJson>,
    pub note: Option<String>,
    pub mission: ApprovedMission,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PermitJson {
    pub number: String,
    pub note: Option<String>,
}

impl PermitJson {
    fn of(permit: &Permit) -> PermitJson {
        PermitJson {
            number: permit.number().to_owned(),
            note: permit.note().map(str::to_owned),
        }
    }
}

/// The library mission an approval stored, and the only revision of it that may upload.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ApprovedMission {
    pub key: MissionKey,
    pub revision: u32,
}

/// What an approval asks, checked.
pub(crate) struct Approve {
    pub sysid: Sysid,
    pub accepted: Vec<TargetId>,
    pub altitude_permit: Option<Permit>,
    pub note: Option<String>,
}

/// Why intake refused a request. Nothing was stored.
#[derive(Debug, Clone, PartialEq)]
pub enum IntakeError {
    Invalid(ParseError),
    /// Another request is stored under this id.
    Conflict {
        id: ReshootRequestId,
    },
    Storage,
}

impl From<StoreError> for IntakeError {
    fn from(error: StoreError) -> IntakeError {
        tracing::error!(%error, "reshoot request store failed");
        IntakeError::Storage
    }
}

impl From<rusqlite::Error> for IntakeError {
    fn from(error: rusqlite::Error) -> IntakeError {
        StoreError::from(error).into()
    }
}

impl ReshootIntake {
    pub async fn intake(
        &self,
        request: ReshootRequest,
        arrival: Arrival,
    ) -> Result<Intake, IntakeError> {
        self.requests
            .take_in(request, arrival)
            .await
            .map(|(intake, _)| intake)
    }

    /// `POST /reshoot-requests`: an operator's file. `true` when it was new.
    pub(crate) async fn file(
        &self,
        request: ReshootRequest,
        actor: Actor,
    ) -> Result<(Intake, bool), IntakeError> {
        self.requests
            .take_in(request, Arrival::File { actor })
            .await
    }
}

impl Requests {
    /// Stores `request` unless the same one is stored, then plans it if it is still undecided.
    /// `true` when this call stored it.
    async fn take_in(
        &self,
        request: ReshootRequest,
        arrival: Arrival,
    ) -> Result<(Intake, bool), IntakeError> {
        check(&request).map_err(IntakeError::Invalid)?;
        let id = request.id;
        let body = serde_json::to_string(&request).expect("a request serializes");
        let world = request
            .world
            .as_ref()
            .map(|world| serde_json::to_string(world).expect("a world reference serializes"));
        let round = request.round;
        let source = arrival.column();
        let (status, fresh) = self
            .store
            .write(Durability::Normal, move |tx| {
                if let Some((stored, status)) = read_row(tx, id)? {
                    return if stored == body {
                        Ok((status, false))
                    } else {
                        Err(IntakeError::Conflict { id })
                    };
                }
                tx.execute(
                    "INSERT INTO reshoot_requests \
                     (id, world, round, received_at, source, body_json, status) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'received')",
                    params![
                        id.to_string(),
                        world,
                        round,
                        library::now_ms(),
                        source,
                        body
                    ],
                )?;
                Ok((ReshootStatus::Received, true))
            })
            .await?;
        let (status, plan) = match status {
            ReshootStatus::Received | ReshootStatus::Planned => {
                match self.plan_stored(&request).await {
                    Ok(plan) => (ReshootStatus::Planned, Some(plan)),
                    Err(Unplannable::Storage) => return Err(IntakeError::Storage),
                    Err(_) => (status, None),
                }
            }
            decided => (decided, None),
        };
        Ok((Intake { id, status, plan }, fresh))
    }

    /// A fresh plan of the whole request; a `received` request becomes `planned`.
    async fn plan_stored(&self, request: &ReshootRequest) -> Result<ReshootPlan, Unplannable> {
        let plan = judge::plan(&self.inputs, request, None).await?;
        let id = request.id.to_string();
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE reshoot_requests SET status = 'planned' \
                     WHERE id = ?1 AND status = 'received'",
                    params![id],
                )
                .map_err(StoreError::from)
            })
            .await
            .map_err(|error: StoreError| {
                tracing::error!(%error, "reshoot request store failed");
                Unplannable::Storage
            })?;
        Ok(plan)
    }

    /// The stored request and its status.
    async fn stored(
        &self,
        id: ReshootRequestId,
    ) -> Result<(ReshootRequest, ReshootStatus), ReshootError> {
        let row = self.store.read(move |conn| read_row(conn, id)).await?;
        let (body, status) = row.ok_or(ReshootError::UnknownRequest)?;
        let request =
            serde_json::from_str(&body).map_err(|_| corrupt("reshoot_requests.body_json"))?;
        Ok((request, status))
    }
}

impl ReshootIntake {
    /// The round of the request stored under `id`, which the field analyser numbers the next
    /// request of a reshoot sortie from (G6-20). `None` when no request is stored under it.
    pub async fn round_of(&self, id: ReshootRequestId) -> Result<Option<u16>, StoreError> {
        self.requests
            .store
            .read(move |conn| {
                let round: Option<i64> = conn
                    .query_row(
                        "SELECT round FROM reshoot_requests WHERE id = ?1",
                        params![id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?;
                round
                    .map(|round| {
                        u16::try_from(round).map_err(|_| corrupt("reshoot_requests.round"))
                    })
                    .transpose()
            })
            .await
    }
}

fn read_row(
    conn: &rusqlite::Connection,
    id: ReshootRequestId,
) -> Result<Option<(String, ReshootStatus)>, StoreError> {
    let row = conn
        .query_row(
            "SELECT body_json, status FROM reshoot_requests WHERE id = ?1",
            params![id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    row.map(|(body, status)| Ok((body, ReshootStatus::parse(&status)?)))
        .transpose()
}

fn corrupt(what: &str) -> StoreError {
    tracing::error!(what, "a stored reshoot row does not read");
    StoreError::Sqlite(rusqlite::Error::InvalidQuery)
}

impl ReshootDecisions {
    /// A fresh plan of an undecided request.
    pub async fn plan(&self, id: ReshootRequestId) -> Result<ReshootPlan, ReshootError> {
        let (request, status) = self.requests.stored(id).await?;
        undecided(status)?;
        Ok(self.requests.plan_stored(&request).await?)
    }

    /// Plans the accepted targets again, and stores their mission with the approval when every
    /// one is still kept and each above the limit has an approval number.
    pub(crate) async fn approve(
        &self,
        id: ReshootRequestId,
        approve: Approve,
        actor: Actor,
    ) -> Result<ReshootApproval, ReshootError> {
        let (request, status) = self.requests.stored(id).await?;
        undecided(status)?;
        if status == ReshootStatus::Received {
            return Err(ReshootError::NotPlanned { status });
        }
        let unknown: Vec<(TargetId, &'static str)> = approve
            .accepted
            .iter()
            .filter(|accepted| !request.targets.iter().any(|t| &t.id == *accepted))
            .map(|accepted| (accepted.clone(), "unknown_target"))
            .collect();
        if !unknown.is_empty() {
            return Err(ReshootError::TargetsNotKept(unknown));
        }
        let plan = judge::plan(&self.requests.inputs, &request, Some(&approve.accepted)).await?;
        if !plan.dropped.is_empty() {
            return Err(ReshootError::TargetsNotKept(
                plan.dropped
                    .iter()
                    .map(|d| (d.target.clone(), reason_name(d.reason)))
                    .collect(),
            ));
        }
        if !plan.needs_altitude_approval.is_empty() && approve.altitude_permit.is_none() {
            return Err(ReshootError::PermitRequired {
                targets: plan
                    .needs_altitude_approval
                    .iter()
                    .map(|flag| flag.target.clone())
                    .collect(),
                limit_m: plan.limit_m,
            });
        }

        let operator = updated_by(&actor);
        let at = library::now_ms();
        let Approve {
            sysid,
            accepted,
            altitude_permit,
            note,
        } = approve;
        let permit = altitude_permit.as_ref().map(PermitJson::of);
        let decision_actor = actor.clone();
        let approval = self
            .library
            .insert_reshoot(plan.mission, actor, id, move |tx, mission| {
                decide(tx, id, ReshootStatus::Approved)?;
                let key = mission.summary.key.clone();
                let revision = mission.summary.revision;
                tx.execute(
                    "INSERT INTO reshoot_approvals (request, operator, at, sysid, accepted_json, \
                     permit_json, note, mission_key, revision) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        id.to_string(),
                        operator,
                        at,
                        sysid.get(),
                        json!(accepted).to_string(),
                        permit.as_ref().map(|p| json!(p).to_string()),
                        note,
                        key.as_str(),
                        revision,
                    ],
                )?;
                record_audit(
                    tx,
                    &decision_actor,
                    APPROVE,
                    &target(id),
                    &json!({
                        "sysid": sysid.get(),
                        "request": id,
                        "accepted": accepted,
                        "mission": key.as_str(),
                        "revision": revision,
                        "permit": permit,
                        "note": note,
                    }),
                )?;
                Ok::<_, ReshootError>(ReshootApproval {
                    request: id,
                    operator,
                    at,
                    sysid: sysid.get(),
                    accepted,
                    altitude_permit: permit,
                    note,
                    mission: ApprovedMission { key, revision },
                })
            })
            .await?;
        Ok(approval)
    }

    pub(crate) async fn reject(
        &self,
        id: ReshootRequestId,
        note: Option<String>,
        actor: Actor,
    ) -> Result<Intake, ReshootError> {
        let (_, status) = self.requests.stored(id).await?;
        undecided(status)?;
        if status == ReshootStatus::Received {
            return Err(ReshootError::NotPlanned { status });
        }
        self.requests
            .store
            .write(Durability::Normal, move |tx| {
                decide(tx, id, ReshootStatus::Rejected)?;
                record_audit(
                    tx,
                    &actor,
                    REJECT,
                    &target(id),
                    &json!({ "request": id, "note": note }),
                )?;
                Ok::<_, ReshootError>(())
            })
            .await?;
        Ok(Intake {
            id,
            status: ReshootStatus::Rejected,
            plan: None,
        })
    }
}

/// Refuses a decided request.
fn undecided(status: ReshootStatus) -> Result<(), ReshootError> {
    match status {
        ReshootStatus::Approved | ReshootStatus::Rejected => {
            Err(ReshootError::AlreadyDecided { status })
        }
        ReshootStatus::Received | ReshootStatus::Planned => Ok(()),
    }
}

/// The one decision: from `planned` only. Another decision that got there first refuses this one
/// with the status it left.
fn decide(
    tx: &Transaction<'_>,
    id: ReshootRequestId,
    to: ReshootStatus,
) -> Result<(), ReshootError> {
    let changed = tx.execute(
        "UPDATE reshoot_requests SET status = ?2 WHERE id = ?1 AND status = 'planned'",
        params![id.to_string(), to.as_str()],
    )?;
    if changed == 1 {
        return Ok(());
    }
    let status = read_row(tx, id)?
        .map(|(_, status)| status)
        .ok_or(ReshootError::UnknownRequest)?;
    Err(match status {
        ReshootStatus::Received | ReshootStatus::Planned => ReshootError::NotPlanned { status },
        decided => ReshootError::AlreadyDecided { status: decided },
    })
}

fn target(id: ReshootRequestId) -> String {
    format!("/api/ops/v1/reshoot-requests/{id}")
}

fn reason_name(reason: DropReason) -> &'static str {
    match reason {
        DropReason::TerrainUnknown => "terrain_unknown",
        DropReason::Airspace => "airspace",
        DropReason::Fence => "fence",
        DropReason::Clearance => "clearance",
        DropReason::OverBudget => "over_budget",
        DropReason::AltitudeOutOfRange => "altitude_out_of_range",
    }
}

// ---------------------------------------------------------------------------------------------
// The upload's reshoot gate.

/// Why an upload of a reshoot mission is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotApproved {
    /// The mission is not the one an approval stored: a copy, an import, or a plan naming a
    /// request by hand.
    NotFromApproval,
    RevisionChanged,
    OtherVehicle,
}

impl NotApproved {
    pub fn as_str(self) -> &'static str {
        match self {
            NotApproved::NotFromApproval => "not_from_approval",
            NotApproved::RevisionChanged => "revision_changed",
            NotApproved::OtherVehicle => "other_vehicle",
        }
    }
}

/// What the upload of revision `revision` of `key` to `sysid` must hold when its plan is a
/// reshoot (I1, I2, I7): the approval's altitude number when it is one, `None` for any other
/// mission.
pub(crate) async fn upload_gate(
    store: &Store,
    key: &MissionKey,
    revision: u32,
    plan: &MissionPlan,
    sysid: Sysid,
    airspace_permit: bool,
) -> Result<Option<Permit>, UploadError> {
    let named = revisits(plan);
    let key = key.clone();
    let approval = store
        .read(move |conn| {
            let source = library::source_request(conn, &key)?;
            let approval = match &source {
                None => None,
                Some(request) => conn
                    .query_row(
                        "SELECT mission_key, revision, sysid, permit_json FROM reshoot_approvals \
                         WHERE request = ?1",
                        params![request],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, u32>(1)?,
                                row.get::<_, u8>(2)?,
                                row.get::<_, Option<String>>(3)?,
                            ))
                        },
                    )
                    .optional()?,
            };
            Ok::<_, LibraryError>((key, source, approval))
        })
        .await
        .map_err(|_| UploadError::Storage)?;
    let (key, source, approval) = approval;
    let request = match (&source, named.first()) {
        (None, None) => return Ok(None),
        (Some(source), _) => source.clone(),
        (None, Some(named)) => named.to_string(),
    };
    let refuse = |reason: NotApproved| UploadError::ReshootNotApproved {
        request: request.clone(),
        reason: reason.as_str(),
    };
    if source.is_none() || named.iter().any(|named| named.to_string() != request) {
        return Err(refuse(NotApproved::NotFromApproval));
    }
    let Some((approved_key, approved_revision, approved_sysid, permit)) = approval else {
        return Err(refuse(NotApproved::NotFromApproval));
    };
    if approved_key != key.as_str() {
        return Err(refuse(NotApproved::NotFromApproval));
    }
    if approved_revision != revision {
        return Err(refuse(NotApproved::RevisionChanged));
    }
    if approved_sysid != sysid.get() {
        return Err(refuse(NotApproved::OtherVehicle));
    }
    if airspace_permit {
        return Err(UploadError::ReshootAirspacePermitRefused { request });
    }
    let permit = permit
        .map(|text| {
            let value: Value = serde_json::from_str(&text).map_err(|_| UploadError::Storage)?;
            Permit::new(
                value["number"].as_str().unwrap_or_default(),
                value["note"].as_str(),
            )
            .map_err(|_| UploadError::Storage)
        })
        .transpose()?;
    Ok(permit)
}

// ---------------------------------------------------------------------------------------------
// Refusals.

#[derive(Debug, Clone, PartialEq)]
pub enum ReshootError {
    TooLarge,
    InvalidRequest(ParseError),
    Conflict {
        id: ReshootRequestId,
    },
    UnknownRequest,
    InvalidApproval {
        field: &'static str,
        reason: String,
    },
    InvalidRejection {
        field: &'static str,
        reason: String,
    },
    InvalidPermit {
        field: &'static str,
        reason: &'static str,
    },
    /// Accepted targets the plan does not keep, each with why.
    TargetsNotKept(Vec<(TargetId, &'static str)>),
    PermitRequired {
        targets: Vec<TargetId>,
        limit_m: u32,
    },
    AlreadyDecided {
        status: ReshootStatus,
    },
    NotPlanned {
        status: ReshootStatus,
    },
    FencesUnknown,
    LimitUnknown,
    /// The mission the approval would store fails the library's plan check.
    InvalidMission(Vec<PlanIssue>),
    Storage,
}

impl From<StoreError> for ReshootError {
    fn from(error: StoreError) -> ReshootError {
        tracing::error!(%error, "reshoot request store failed");
        ReshootError::Storage
    }
}

impl From<rusqlite::Error> for ReshootError {
    fn from(error: rusqlite::Error) -> ReshootError {
        StoreError::from(error).into()
    }
}

impl From<LibraryError> for ReshootError {
    fn from(error: LibraryError) -> ReshootError {
        match error {
            LibraryError::InvalidPlan(issues) => ReshootError::InvalidMission(issues),
            _ => ReshootError::Storage,
        }
    }
}

impl From<Unplannable> for ReshootError {
    fn from(unplannable: Unplannable) -> ReshootError {
        match unplannable {
            Unplannable::FencesUnknown => ReshootError::FencesUnknown,
            Unplannable::LimitUnknown => ReshootError::LimitUnknown,
            Unplannable::Storage => ReshootError::Storage,
        }
    }
}

impl From<IntakeError> for ReshootError {
    fn from(error: IntakeError) -> ReshootError {
        match error {
            IntakeError::Invalid(error) => ReshootError::InvalidRequest(error),
            IntakeError::Conflict { id } => ReshootError::Conflict { id },
            IntakeError::Storage => ReshootError::Storage,
        }
    }
}

impl DomainError for ReshootError {
    fn code(&self) -> &'static str {
        match self {
            ReshootError::TooLarge => "reshoot_request_too_large",
            ReshootError::InvalidRequest(_) => "invalid_reshoot_request",
            ReshootError::Conflict { .. } => "reshoot_request_conflict",
            ReshootError::UnknownRequest => "unknown_reshoot_request",
            ReshootError::InvalidApproval { .. } => "invalid_approval",
            ReshootError::InvalidRejection { .. } => "invalid_rejection",
            ReshootError::InvalidPermit { .. } => "invalid_permit",
            ReshootError::TargetsNotKept(_) => "reshoot_target_not_kept",
            ReshootError::PermitRequired { .. } => "altitude_permit_required",
            ReshootError::AlreadyDecided { .. } => "reshoot_already_decided",
            ReshootError::NotPlanned { .. } => "reshoot_not_planned",
            ReshootError::FencesUnknown => "fences_unknown",
            ReshootError::LimitUnknown => "altitude_limit_unknown",
            ReshootError::InvalidMission(_) => "invalid_mission",
            ReshootError::Storage => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ReshootError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ReshootError::InvalidRequest(_)
            | ReshootError::InvalidApproval { .. }
            | ReshootError::InvalidRejection { .. }
            | ReshootError::InvalidPermit { .. }
            | ReshootError::InvalidMission(_) => StatusCode::UNPROCESSABLE_ENTITY,
            ReshootError::UnknownRequest => StatusCode::NOT_FOUND,
            ReshootError::Conflict { .. }
            | ReshootError::TargetsNotKept(_)
            | ReshootError::PermitRequired { .. }
            | ReshootError::AlreadyDecided { .. }
            | ReshootError::NotPlanned { .. } => StatusCode::CONFLICT,
            ReshootError::FencesUnknown | ReshootError::LimitUnknown | ReshootError::Storage => {
                StatusCode::SERVICE_UNAVAILABLE
            }
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        let mut put = |name: &str, value: Value| {
            params.insert(name.to_owned(), value);
        };
        match self {
            ReshootError::TooLarge => {
                put("max_bytes", json!(world_api::reshoot::MAX_REQUEST_BYTES));
            }
            ReshootError::InvalidRequest(error) => {
                put("field", json!(error.field));
                put("reason", json!(error.reason));
            }
            ReshootError::Conflict { id } => put("id", json!(id)),
            ReshootError::InvalidApproval { field, reason }
            | ReshootError::InvalidRejection { field, reason } => {
                put("field", json!(field));
                put("reason", json!(reason));
            }
            ReshootError::InvalidPermit { field, reason } => {
                put("field", json!(field));
                put("reason", json!(reason));
            }
            ReshootError::TargetsNotKept(targets) => put(
                "targets",
                targets
                    .iter()
                    .map(|(id, reason)| json!({ "id": id, "reason": reason }))
                    .collect(),
            ),
            ReshootError::PermitRequired { targets, limit_m } => {
                put("targets", json!(targets));
                put("limit_m", json!(limit_m));
            }
            ReshootError::AlreadyDecided { status } | ReshootError::NotPlanned { status } => {
                put("status", json!(status));
            }
            ReshootError::InvalidMission(issues) => put("issues", json!(issues)),
            _ => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}
