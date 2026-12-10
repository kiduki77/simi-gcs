//! Releasing a sortie's originals on the companion (spec REC-20), at the appendix B site
//! `SortieRelease` under the `Maintenance` policy.

use std::collections::HashMap;
use std::num::NonZeroU64;

use axum::Json;
use axum::extract::{Path, State};
use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, BoxFuture};
use simi_store::StoreError;
use simi_store::rusqlite::Connection;
use utoipa::ToSchema;

use crate::RecordsError;
use crate::index::{DeviceId, SortieId};
use crate::retrieval::Retrievals;

/// The companion's release call, as the assembly reaches it.
pub trait CompanionReleasePort: Send + Sync + 'static {
    /// The sysid this device is paired to now; `None` when it is released or unknown.
    fn paired_sysid(&self, device: &DeviceId) -> Option<Sysid>;

    /// Sends the DELETE to the agent paired to `sysid`, only if that agent is `device` when this
    /// is called. Otherwise `NotPaired`, and nothing is sent.
    fn release(
        &self,
        sysid: Sysid,
        device: &DeviceId,
        sortie: &SortieId,
        generation: NonZeroU64,
    ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>>;
}

/// What the drone answered to `DELETE /api/v1/sorties/{id}?generation=g`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseAnswer {
    /// Signed 200 naming the sortie. `already` is the drone's tombstone answer; `generation` is
    /// the one it names, if any.
    Released {
        generation: Option<NonZeroU64>,
        already: bool,
        reason: SortieReleaseVehicleReason,
    },
    GenerationMismatch {
        vehicle_generation: NonZeroU64,
    },
    LogPending,
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseCallError {
    /// `sysid` is not paired to the device now. Nothing was sent.
    NotPaired,
    /// Transport error, timeout, unsigned or forged answer, or another status.
    Lost,
    /// Signed 200 that does not name the sortie, or does not parse.
    Invalid,
}

/// `POST /sorties/{device_id}/{sortie_id}/release`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SortieReleaseRequest {
    /// The generation the archive holds and the caller means to release.
    #[schema(value_type = u64, minimum = 1)]
    pub generation: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortieReleaseState {
    Pending,
    Released,
    Unknown,
    Refused,
}

impl SortieReleaseState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SortieReleaseState::Pending => "pending",
            SortieReleaseState::Released => "released",
            SortieReleaseState::Unknown => "unknown",
            SortieReleaseState::Refused => "refused",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        [
            SortieReleaseState::Pending,
            SortieReleaseState::Released,
            SortieReleaseState::Unknown,
            SortieReleaseState::Refused,
        ]
        .into_iter()
        .find(|state| state.as_str() == text)
    }
}

/// How the release attempts of one generation of a sortie add up.
#[derive(Debug, Default, Clone, Copy)]
struct Attempts {
    released: bool,
    unknown: bool,
    latest: Option<SortieReleaseState>,
}

impl Attempts {
    fn add(&mut self, state: SortieReleaseState) {
        self.released |= state == SortieReleaseState::Released;
        self.unknown |= state == SortieReleaseState::Unknown;
        self.latest = Some(state);
    }

    /// `released` if any attempt is, else `unknown` if any is, else the latest attempt's state.
    fn state(self) -> Option<SortieReleaseState> {
        if self.released {
            Some(SortieReleaseState::Released)
        } else if self.unknown {
            Some(SortieReleaseState::Unknown)
        } else {
            self.latest
        }
    }
}

/// The release state of each `(sortie, generation)` of the device that has a release row.
pub(crate) fn release_states(
    conn: &Connection,
    device: &DeviceId,
) -> Result<HashMap<(SortieId, NonZeroU64), SortieReleaseState>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT sortie_id, generation, state FROM sortie_releases WHERE device_id = ?1
             ORDER BY id",
    )?;
    let rows = statement.query_map([device.as_str()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut attempts: HashMap<(SortieId, NonZeroU64), Attempts> = HashMap::new();
    for row in rows {
        let (sortie, generation, state) = row?;
        let read =
            SortieId::parse(&sortie).zip(u64::try_from(generation).ok().and_then(NonZeroU64::new));
        let (Some(key), Some(state)) = (read, SortieReleaseState::parse(&state)) else {
            return Err(corrupt());
        };
        attempts.entry(key).or_default().add(state);
    }
    Ok(attempts
        .into_iter()
        .filter_map(|(key, attempts)| Some((key, attempts.state()?)))
        .collect())
}

fn corrupt() -> StoreError {
    StoreError::from(simi_store::rusqlite::Error::FromSqlConversionFailure(
        0,
        simi_store::rusqlite::types::Type::Text,
        "sortie_releases holds a value this build does not read".into(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortieReleaseReason {
    GcsRestarted,
    OutcomeUnsaved,
    AnswerLost,
    AnswerInvalid,
    Unconfirmed,
    VehicleStillLists,
    NewerGeneration,
    LogPending,
    NotOnVehicle,
    ReleasedElsewhere,
    NotPaired,
    VehicleArmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortieReleaseVehicleReason {
    ReleasedByGcs,
    DiskFloor,
    Unknown,
}

/// One release attempt, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SortieRelease {
    pub release_id: i64,
    pub device_id: String,
    pub sortie_id: String,
    pub generation: u64,
    pub state: SortieReleaseState,
    pub reason: Option<SortieReleaseReason>,
    pub vehicle_reason: Option<SortieReleaseVehicleReason>,
    pub vehicle_generation: Option<u64>,
    pub sysid: u8,
    pub file_count: u32,
    pub total_bytes: u64,
    /// 1-based ordinal among rows of (device, sortie, generation).
    pub attempt: u32,
    pub requested_by: String,
    pub requested_at_ms: i64,
    pub answered_at_ms: Option<i64>,
}

impl Retrievals {
    async fn release(
        &self,
        _actor: &Actor,
        _device_id: String,
        _sortie_id: String,
        _request: SortieReleaseRequest,
    ) -> Result<SortieRelease, RecordsError> {
        todo!("G6-03 release")
    }
}

/// Releases the sortie's originals on the companion once the archive holds every file of the
/// generation the vehicle lists, re-hashed and synced. Admins may.
#[utoipa::path(post, path = "/sorties/{device_id}/{sortie_id}/release",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    request_body = SortieReleaseRequest,
    responses(
        (status = 200, body = SortieRelease),
        (status = 404, description = "sortie_not_held, device_not_paired or sortie_not_on_vehicle"),
        (status = 409, description = "vehicle_armed, retrieval_in_progress, release_in_progress, release_generation_stale, sortie_partially_downloaded, sortie_not_verified, release_refused_newer_generation, sortie_log_pending, sortie_changed or sortie_released_elsewhere"),
        (status = 500, description = "internal_error"),
        (status = 502, description = "release_unknown, release_not_applied or companion_listing_failed"),
        (status = 503, description = "companion_unreachable"),
    ))]
pub(crate) async fn release_sortie(
    State(retrievals): State<Retrievals>,
    actor: Actor,
    Path((device_id, sortie_id)): Path<(String, String)>,
    Json(request): Json<SortieReleaseRequest>,
) -> Result<Json<SortieRelease>, RecordsError> {
    Ok(Json(
        retrievals
            .release(&actor, device_id, sortie_id, request)
            .await?,
    ))
}
