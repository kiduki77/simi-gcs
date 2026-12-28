//! `/api/ops/v1/fences` and the clamp preview, and the JSON form of fences and breaches.
//!
//! Operators read and write fences; every write is audited in its own transaction with the fence
//! it wrote. The clamp preview answers what a goto to a point would do right now, with the same
//! function the command path uses.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::{self as api, FenceBlock, FenceKind, FenceName, Freshness, Sysid, VehicleStates};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_geo::ValidPolygon;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes, record_audit,
};
use utoipa::ToSchema;

use super::registry::{FenceDraft, FenceRegistry, FenceWriteError};
use super::{AppliesTo, ClampResult, Fence, Fences, clamp};
use crate::http::{Position, Reader, UnknownVehicle};

const PUT: EventKind = EventKind::setting("ops.fence.put");
const DELETE: EventKind = EventKind::setting("ops.fence.delete");
/// Names travel in paths, so they stay short and printable.
pub const MAX_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FenceKindName {
    KeepIn,
    KeepOut,
}

impl From<FenceKind> for FenceKindName {
    fn from(kind: FenceKind) -> Self {
        match kind {
            FenceKind::KeepIn => Self::KeepIn,
            FenceKind::KeepOut => Self::KeepOut,
        }
    }
}

impl From<FenceKindName> for FenceKind {
    fn from(kind: FenceKindName) -> Self {
        match kind {
            FenceKindName::KeepIn => Self::KeepIn,
            FenceKindName::KeepOut => Self::KeepOut,
        }
    }
}

/// One registered fence.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FenceView {
    pub name: String,
    pub kind: FenceKindName,
    /// A GeoJSON Polygon geometry, one ring of `[lon, lat]`.
    #[schema(value_type = Object)]
    pub polygon: Value,
    /// `null` for every vehicle.
    pub applies_to: Option<Vec<u8>>,
    pub revision: u64,
    pub updated_by: String,
    /// Unix milliseconds.
    pub updated_at_ms: i64,
}

impl From<&Fence> for FenceView {
    fn from(fence: &Fence) -> Self {
        Self {
            name: fence.name.as_str().to_owned(),
            kind: fence.kind.into(),
            polygon: fence.polygon.to_geojson(),
            applies_to: match &fence.applies_to {
                AppliesTo::All => None,
                AppliesTo::Only(sysids) => Some(sysids.iter().map(|s| s.get()).collect()),
            },
            revision: fence.revision,
            updated_by: fence.updated_by.clone(),
            updated_at_ms: fence.updated_at_ms,
        }
    }
}

/// The registry. `not_loaded` until the table was read: every fenced move is then refused as
/// `geofence_unknown`, which is not the same as no fences.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FenceRegistryView {
    NotLoaded,
    Loaded { fences: Vec<FenceView> },
}

impl From<&Fences> for FenceRegistryView {
    fn from(fences: &Fences) -> Self {
        match fences {
            Fences::NotLoaded => Self::NotLoaded,
            Fences::Loaded(set) => Self::Loaded {
                fences: set
                    .iter()
                    .map(|fence| FenceView::from(fence.as_ref()))
                    .collect(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FenceBlockName {
    PathCrosses,
    ShortMove,
    TowardBreach,
    OutsideArea,
}

impl From<FenceBlock> for FenceBlockName {
    fn from(why: FenceBlock) -> Self {
        match why {
            FenceBlock::PathCrosses => Self::PathCrosses,
            FenceBlock::ShortMove => Self::ShortMove,
            FenceBlock::TowardBreach => Self::TowardBreach,
            FenceBlock::OutsideArea => Self::OutsideArea,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct PutFence {
    kind: FenceKindName,
    /// A GeoJSON Polygon geometry, one ring of `[lon, lat]`, closed.
    #[schema(value_type = Object)]
    polygon: Value,
    /// `null` or left out for every vehicle; otherwise a non-empty list of sysids.
    applies_to: Option<Vec<u8>>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct ClampPreviewBody {
    lat_deg: f64,
    lon_deg: f64,
}

/// What a goto to the point would do now.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ClampPreview {
    Unchanged,
    Clamped {
        applied: Position,
        fence: String,
    },
    Blocked {
        fence: String,
        why: FenceBlockName,
    },
    /// The registry is unread (`geofence_unknown`).
    Unknown,
    /// A fence applies and the vehicle's position is unknown or stale, so the path cannot be
    /// drawn. A goto is refused as `observation_unknown` or `observation_stale`.
    NoFreshPosition,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FenceError {
    UnknownFence,
    /// `problem` names what is wrong.
    InvalidFence {
        problem: String,
    },
    /// The point is not a WGS84 position.
    InvalidTarget,
    StorageUnavailable,
}

impl DomainError for FenceError {
    fn code(&self) -> &'static str {
        match self {
            Self::UnknownFence => "unknown_fence",
            Self::InvalidFence { .. } => "invalid_fence",
            Self::InvalidTarget => "invalid_target",
            Self::StorageUnavailable => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::UnknownFence => StatusCode::NOT_FOUND,
            Self::InvalidFence { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::InvalidTarget => StatusCode::BAD_REQUEST,
            Self::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let Self::InvalidFence { problem } = self {
            params.insert("problem".to_owned(), problem.clone().into());
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "fences_delete_fence_unknown_fence",
            "fences_upsert_fence_invalid_fence",
            "fences_storage_unavailable",
            "errors_mission_fence_invalid_polygon",
        ]
    }
}

impl IntoResponse for FenceError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

impl From<FenceWriteError> for FenceError {
    fn from(error: FenceWriteError) -> Self {
        match error {
            FenceWriteError::UnknownFence => Self::UnknownFence,
            FenceWriteError::Store(error) => {
                tracing::error!(%error, "fence store failed");
                Self::StorageUnavailable
            }
            FenceWriteError::Reload => Self::StorageUnavailable,
        }
    }
}

#[derive(Clone)]
struct FenceApi {
    registry: FenceRegistry,
    states: Arc<dyn VehicleStates>,
    reader: Reader,
}

/// `GET /fences`, `PUT /fences/{name}`, `DELETE /fences/{name}` and
/// `POST /vehicles/{sysid}/clamp-preview`, for `/api/ops/v1`.
pub fn routes(registry: FenceRegistry, states: Arc<dyn VehicleStates>, reader: Reader) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let write = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited(
            "audited in the change's own transaction with the fence written, so the row exists \
             exactly when the change committed",
        ),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(list_fences), read)
        .route(simi_http::handler!(put_fence), write)
        .route(simi_http::handler!(delete_fence), write)
        .route(
            simi_http::handler!(clamp_preview),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the point"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(FenceApi {
            registry,
            states,
            reader,
        })
}

/// Every fence, by name.
#[utoipa::path(get, path = "/fences", responses((status = 200, body = FenceRegistryView)))]
async fn list_fences(State(api): State<FenceApi>) -> Json<FenceRegistryView> {
    Json(FenceRegistryView::from(&api.registry.current()))
}

/// Creates or replaces a fence. A polygon outside the UTM-K area around Korea, one that crosses
/// itself or has holes, one under 1 m2 or 1 m in clearance, over 100 km across, a sliver, or a
/// line as drawn on the map is refused as `invalid_fence`. Nothing is stored then.
#[utoipa::path(
    put,
    path = "/fences/{name}",
    params(("name" = String, Path, max_length = 64)),
    request_body = PutFence,
    responses((status = 200, body = FenceView))
)]
async fn put_fence(
    actor: Actor,
    State(api): State<FenceApi>,
    Path(name): Path<String>,
    Json(body): Json<PutFence>,
) -> Result<Json<FenceView>, FenceError> {
    let (draft, body) = {
        let name = name.clone();
        blocking(move || draft(&name, &body).map(|draft| (draft, body))).await?
    };
    let audited = json!({
        "name": name,
        "kind": body.kind,
        "polygon": draft.polygon.to_geojson(),
        "applies_to": body.applies_to,
    });
    let target = format!("/fences/{name}");
    let written = api
        .registry
        .put(draft, actor_name(&actor), move |tx, revision| {
            let mut params = audited;
            params["revision"] = revision.into();
            record_audit(tx, &actor, PUT, &target, &params)
        })
        .await?;
    Ok(Json(FenceView::from(written.fence.as_ref())))
}

/// Deletes a fence.
#[utoipa::path(
    delete,
    path = "/fences/{name}",
    params(("name" = String, Path, max_length = 64)),
    responses((status = 204))
)]
async fn delete_fence(
    actor: Actor,
    State(api): State<FenceApi>,
    Path(name): Path<String>,
) -> Result<StatusCode, FenceError> {
    let fence = fence_name(&name).ok_or(FenceError::UnknownFence)?;
    let target = format!("/fences/{name}");
    api.registry
        .delete(fence, move |tx| {
            record_audit(tx, &actor, DELETE, &target, &json!({ "name": name }))
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// What a goto of this vehicle to the point would do now: go as is, be pulled back to `applied`,
/// or be refused. Uses the vehicle's position only while it is fresh; without one, any fence
/// that applies refuses.
#[utoipa::path(
    post,
    path = "/vehicles/{sysid}/clamp-preview",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = ClampPreviewBody,
    responses((status = 200, body = ClampPreview))
)]
async fn clamp_preview(
    State(api): State<FenceApi>,
    Path(sysid): Path<u8>,
    Json(body): Json<ClampPreviewBody>,
) -> Result<Json<ClampPreview>, Response> {
    let snapshot = Sysid::new(sysid)
        .and_then(|id| api.states.snapshot(id))
        .ok_or_else(|| UnknownVehicle(sysid).into_response())?;
    let valid = |v: f64, limit: f64| v.is_finite() && v.abs() <= limit;
    if !(valid(body.lat_deg, 90.0) && valid(body.lon_deg, 180.0)) {
        return Err(FenceError::InvalidTarget.into_response());
    }
    let target = api::Position {
        lat_deg: body.lat_deg,
        lon_deg: body.lon_deg,
    };
    let Fences::Loaded(set) = api.registry.current() else {
        return Ok(Json(ClampPreview::Unknown));
    };
    let now = api.reader.now().mono;
    let here = match snapshot.position.as_of(now) {
        Freshness::Fresh { value, .. } if snapshot.identity.observations_trusted() => Some(*value),
        _ => None,
    };
    let sysid = snapshot.sysid;
    let result = blocking(move || clamp(sysid, here, target, &set)).await;
    Ok(Json(match result {
        ClampResult::Unchanged => ClampPreview::Unchanged,
        ClampResult::Clamped { applied, fence } => ClampPreview::Clamped {
            applied: applied.into(),
            fence: fence.as_str().to_owned(),
        },
        ClampResult::Blocked(refusal) => ClampPreview::Blocked {
            fence: refusal.fence.as_str().to_owned(),
            why: refusal.why.into(),
        },
        ClampResult::NoFreshPosition => ClampPreview::NoFreshPosition,
    }))
}

/// Polygon validation is quadratic in the vertices and a clamp over many vertices takes tens of
/// milliseconds, so both run off the async threads.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

pub(crate) fn fence_name(name: &str) -> Option<FenceName> {
    let printable = name.chars().all(|c| !c.is_control() && c != '/');
    (name.chars().count() <= MAX_NAME_CHARS && printable)
        .then(|| FenceName::new(name))
        .flatten()
}

fn draft(name: &str, body: &PutFence) -> Result<FenceDraft, FenceError> {
    let invalid = |problem: String| FenceError::InvalidFence { problem };
    let name = fence_name(name).ok_or_else(|| {
        invalid(format!(
            "name must be 1 to {MAX_NAME_CHARS} printable characters without '/'"
        ))
    })?;
    let polygon =
        ValidPolygon::try_from(&body.polygon).map_err(|error| invalid(error.to_string()))?;
    let applies_to = match &body.applies_to {
        None => AppliesTo::All,
        Some(ids) => {
            let sysids = ids
                .iter()
                .map(|&id| {
                    Sysid::new(id).ok_or_else(|| invalid(format!("sysid {id} is not a vehicle")))
                })
                .collect::<Result<BTreeSet<Sysid>, FenceError>>()?;
            AppliesTo::only(sysids).ok_or_else(|| invalid("applies_to is empty".to_owned()))?
        }
    };
    Ok(FenceDraft {
        name,
        kind: body.kind.into(),
        polygon,
        applies_to,
    })
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}
