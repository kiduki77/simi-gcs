//! Releasing a sortie's originals on the companion (spec REC-20), at the appendix B site
//! `SortieRelease` under the `Maintenance` policy.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::OpenOptions;
use std::num::NonZeroU64;
use std::path::{Path as FsPath, PathBuf};
use std::time::SystemTime;

use axum::Json;
use axum::extract::{Path, State};
use ops_api::{ArmedGuard, BlockReason, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, BoxFuture, EventKind, record_audit};
use simi_store::rusqlite::{self, Connection, OptionalExtension, params};
use simi_store::{Durability, StoreError};
use tokio::sync::oneshot;
use utoipa::ToSchema;

use crate::index::{
    self, ArchiveState, DeviceId, Holding, SortieFile, SortieId, SortieKey, generation_column,
};
use crate::listing::{CompanionListing, ListingError, OfferState};
use crate::retrieval::fetch::{file_len, sha256_of, sync_dir};
use crate::retrieval::{OPEN_STATES, Retrievals, SlotHolder};
use crate::{RecordsError, VerifyProblem, unix_ms};

const RELEASE: EventKind = EventKind::setting("records.sortie_release");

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
            return Err(StoreError::from(unreadable()));
        };
        attempts.entry(key).or_default().add(state);
    }
    Ok(attempts
        .into_iter()
        .filter_map(|(key, attempts)| Some((key, attempts.state()?)))
        .collect())
}

/// The release state of one generation of a sortie, folded as [`release_states`] folds it. `None`
/// when no attempt of the generation has a row.
pub(crate) fn release_state(
    conn: &Connection,
    key: &SortieKey,
    generation: NonZeroU64,
) -> Result<Option<SortieReleaseState>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT state FROM sortie_releases WHERE device_id = ?1 AND sortie_id = ?2
             AND generation = ?3 ORDER BY id",
    )?;
    let rows = statement.query_map(
        params![
            key.device.as_str(),
            key.sortie.as_str(),
            generation_column(generation)?
        ],
        |row| row.get::<_, String>(0),
    )?;
    let mut attempts = Attempts::default();
    for row in rows {
        let state = SortieReleaseState::parse(&row?).ok_or_else(unreadable)?;
        attempts.add(state);
    }
    Ok(attempts.state())
}

fn unreadable() -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        "sortie_releases holds a value this build does not read".into(),
    )
}

const SELECT_RELEASES: &str = "SELECT id, device_id, sortie_id, generation, state, reason,
    vehicle_reason, vehicle_generation, sysid, file_count, total_bytes, attempt, requested_by,
    requested_at_ms, answered_at_ms FROM sortie_releases";

fn release_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SortieRelease> {
    let unsigned = |value: i64| u64::try_from(value).map_err(|_| unreadable());
    Ok(SortieRelease {
        release_id: row.get(0)?,
        device_id: row.get(1)?,
        sortie_id: row.get(2)?,
        generation: unsigned(row.get(3)?)?,
        state: SortieReleaseState::parse(&row.get::<_, String>(4)?).ok_or_else(unreadable)?,
        reason: row
            .get::<_, Option<String>>(5)?
            .map(|text| SortieReleaseReason::parse(&text).ok_or_else(unreadable))
            .transpose()?,
        vehicle_reason: row
            .get::<_, Option<String>>(6)?
            .map(|text| SortieReleaseVehicleReason::parse(&text).ok_or_else(unreadable))
            .transpose()?,
        vehicle_generation: row.get::<_, Option<i64>>(7)?.map(unsigned).transpose()?,
        sysid: row.get(8)?,
        file_count: row.get(9)?,
        total_bytes: unsigned(row.get(10)?)?,
        attempt: row.get(11)?,
        requested_by: row.get(12)?,
        requested_at_ms: row.get(13)?,
        answered_at_ms: row.get(14)?,
    })
}

/// The generation's `released` row, which settles it for good.
fn released_row(
    conn: &Connection,
    key: &SortieKey,
    generation: NonZeroU64,
) -> Result<Option<SortieRelease>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "{SELECT_RELEASES} WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3
                     AND state = 'released'"
            ),
            params![
                key.device.as_str(),
                key.sortie.as_str(),
                generation_column(generation)?
            ],
            release_row,
        )
        .optional()?)
}

/// Whether an earlier attempt of the generation may have deleted it: its row is `unknown`, or
/// `pending` with no attempt in flight.
fn unsettled(
    conn: &Connection,
    key: &SortieKey,
    generation: NonZeroU64,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sortie_releases WHERE device_id = ?1 AND sortie_id = ?2
             AND generation = ?3 AND state IN ('pending', 'unknown'))",
        params![
            key.device.as_str(),
            key.sortie.as_str(),
            generation_column(generation)?
        ],
        |row| row.get(0),
    )?)
}

fn open_job(conn: &Connection, key: &SortieKey) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM retrieval_jobs WHERE device_id = ?1 AND sortie_id = ?2
                 AND state IN {OPEN_STATES})"
        ),
        params![key.device.as_str(), key.sortie.as_str()],
        |row| row.get(0),
    )?)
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

impl SortieReleaseReason {
    const ALL: [SortieReleaseReason; 12] = [
        SortieReleaseReason::GcsRestarted,
        SortieReleaseReason::OutcomeUnsaved,
        SortieReleaseReason::AnswerLost,
        SortieReleaseReason::AnswerInvalid,
        SortieReleaseReason::Unconfirmed,
        SortieReleaseReason::VehicleStillLists,
        SortieReleaseReason::NewerGeneration,
        SortieReleaseReason::LogPending,
        SortieReleaseReason::NotOnVehicle,
        SortieReleaseReason::ReleasedElsewhere,
        SortieReleaseReason::NotPaired,
        SortieReleaseReason::VehicleArmed,
    ];

    fn as_str(self) -> &'static str {
        match self {
            SortieReleaseReason::GcsRestarted => "gcs_restarted",
            SortieReleaseReason::OutcomeUnsaved => "outcome_unsaved",
            SortieReleaseReason::AnswerLost => "answer_lost",
            SortieReleaseReason::AnswerInvalid => "answer_invalid",
            SortieReleaseReason::Unconfirmed => "unconfirmed",
            SortieReleaseReason::VehicleStillLists => "vehicle_still_lists",
            SortieReleaseReason::NewerGeneration => "newer_generation",
            SortieReleaseReason::LogPending => "log_pending",
            SortieReleaseReason::NotOnVehicle => "not_on_vehicle",
            SortieReleaseReason::ReleasedElsewhere => "released_elsewhere",
            SortieReleaseReason::NotPaired => "not_paired",
            SortieReleaseReason::VehicleArmed => "vehicle_armed",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortieReleaseVehicleReason {
    ReleasedByGcs,
    DiskFloor,
    Unknown,
}

impl SortieReleaseVehicleReason {
    fn as_str(self) -> &'static str {
        match self {
            SortieReleaseVehicleReason::ReleasedByGcs => "released_by_gcs",
            SortieReleaseVehicleReason::DiskFloor => "disk_floor",
            SortieReleaseVehicleReason::Unknown => "unknown",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [
            SortieReleaseVehicleReason::ReleasedByGcs,
            SortieReleaseVehicleReason::DiskFloor,
            SortieReleaseVehicleReason::Unknown,
        ]
        .into_iter()
        .find(|reason| reason.as_str() == text)
    }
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

/// How an attempt that wrote its intent ended: the one outcome write of its own row, and the answer.
#[derive(Debug, Clone, Copy)]
enum Outcome {
    /// The drone answered for exactly the generation, and a listing from the device confirmed it.
    Released(SortieReleaseVehicleReason),
    /// The DELETE may have left and its effect is not known.
    Unknown(SortieReleaseReason),
    /// The guard blocked right before the DELETE. Nothing was sent.
    Armed(BlockReason),
    /// The checked sysid was no longer paired to the device. Nothing was sent.
    NotPaired,
    NewerGeneration(NonZeroU64),
    LogPending,
    NotOnVehicle,
    /// A tombstone of another edition, or of none named.
    ReleasedElsewhere(Option<NonZeroU64>),
}

impl Outcome {
    fn columns(
        self,
    ) -> (
        SortieReleaseState,
        Option<SortieReleaseReason>,
        Option<SortieReleaseVehicleReason>,
        Option<NonZeroU64>,
    ) {
        use SortieReleaseReason as Reason;
        use SortieReleaseState::{Refused, Released, Unknown};
        match self {
            Outcome::Released(vehicle_reason) => (Released, None, Some(vehicle_reason), None),
            Outcome::Unknown(reason) => (Unknown, Some(reason), None, None),
            Outcome::Armed(_) => (Refused, Some(Reason::VehicleArmed), None, None),
            Outcome::NotPaired => (Refused, Some(Reason::NotPaired), None, None),
            Outcome::NewerGeneration(vehicle) => {
                (Refused, Some(Reason::NewerGeneration), None, Some(vehicle))
            }
            Outcome::LogPending => (Refused, Some(Reason::LogPending), None, None),
            Outcome::NotOnVehicle => (Refused, Some(Reason::NotOnVehicle), None, None),
            Outcome::ReleasedElsewhere(vehicle) => {
                (Refused, Some(Reason::ReleasedElsewhere), None, vehicle)
            }
        }
    }

    fn answer(self, row: SortieRelease) -> Result<SortieRelease, RecordsError> {
        Err(match self {
            Outcome::Released(_) => return Ok(row),
            Outcome::Unknown(SortieReleaseReason::VehicleStillLists) => {
                RecordsError::ReleaseNotApplied {
                    release_id: row.release_id,
                }
            }
            Outcome::Unknown(reason) => RecordsError::ReleaseUnknown {
                release_id: row.release_id,
                reason,
            },
            Outcome::Armed(reason) => RecordsError::VehicleArmed { reason },
            Outcome::NotPaired => RecordsError::DeviceNotPaired,
            Outcome::NewerGeneration(vehicle) => RecordsError::ReleaseRefusedNewerGeneration {
                held: row.generation,
                vehicle: vehicle.get(),
            },
            Outcome::LogPending => RecordsError::SortieLogPending,
            Outcome::NotOnVehicle => RecordsError::SortieNotOnVehicle,
            Outcome::ReleasedElsewhere(vehicle) => RecordsError::SortieReleasedElsewhere {
                vehicle_generation: vehicle.map(NonZeroU64::get),
            },
        })
    }
}

/// What the attempt's fresh listing showed, for the listing that confirms the DELETE.
#[derive(Debug, Clone, Copy)]
struct Precondition {
    /// It offered the sortie at the held generation. Otherwise the attempt is a retry.
    offered: bool,
    rejected: usize,
}

/// A held file, or the generation's directories, that the release cannot rely on.
struct Unverified {
    path: Option<String>,
    problem: VerifyProblem,
}

impl Retrievals {
    /// Releases the vehicle's copy of one generation of a held sortie. A `released` row of it, or
    /// a sortie the index does not hold, answers before the slot is asked for, so a release right
    /// after a deletion answers `sortie_not_held` while the cleanup still holds the slot.
    /// Everything after the slot runs in a task that holds it, so a client that goes away does not
    /// stop the attempt; the task writes its outcome, frees the slot, and only then answers.
    async fn release(
        &self,
        actor: &Actor,
        device_id: String,
        sortie_id: String,
        request: SortieReleaseRequest,
    ) -> Result<SortieRelease, RecordsError> {
        let key = DeviceId::parse(&device_id)
            .zip(SortieId::parse(&sortie_id))
            .map(|(device, sortie)| SortieKey { device, sortie })
            .ok_or(RecordsError::SortieNotHeld)?;
        let generation = request.generation;
        let found = key.clone();
        let (released, held) = self
            .parts()
            .store
            .read(move |conn| {
                Ok::<_, StoreError>((
                    released_row(conn, &found, generation)?,
                    index::get(conn, &found)?.is_some(),
                ))
            })
            .await?;
        if let Some(released) = released {
            return Ok(released);
        }
        if !held {
            return Err(RecordsError::SortieNotHeld);
        }
        let guard = self.reserve(&key, SlotHolder::Release)?;
        let (answer, answered) = oneshot::channel();
        let (retrievals, actor) = (self.clone(), actor.clone());
        self.spawn_holding(guard, move |guard| async move {
            let released = retrievals.release_holding(&actor, key, generation).await;
            drop(guard);
            let _ = answer.send(released);
        });
        answered.await.unwrap_or_else(|_| {
            tracing::error!("sortie release task ended without an answer");
            Err(RecordsError::Storage)
        })
    }

    /// The release under the sortie's slot, in the order of the design's tables F and G.
    async fn release_holding(
        &self,
        actor: &Actor,
        key: SortieKey,
        generation: NonZeroU64,
    ) -> Result<SortieRelease, RecordsError> {
        let parts = self.parts();
        let found = key.clone();
        let (released, held, open, unsettled) = parts
            .store
            .read(move |conn| {
                Ok::<_, StoreError>((
                    released_row(conn, &found, generation)?,
                    index::get(conn, &found)?,
                    open_job(conn, &found)?,
                    unsettled(conn, &found, generation)?,
                ))
            })
            .await?;
        if let Some(released) = released {
            return Ok(released);
        }
        let held = held.ok_or(RecordsError::SortieNotHeld)?;
        if held.row.generation != generation {
            return Err(RecordsError::ReleaseGenerationStale {
                held: held.row.generation.get(),
                requested: generation.get(),
            });
        }
        if held.row.holding != Holding::All {
            return Err(RecordsError::SortiePartiallyDownloaded);
        }
        if held.row.archive != ArchiveState::Ok {
            return Err(RecordsError::SortieNotVerified {
                path: None,
                problem: VerifyProblem::ArchiveState,
            });
        }
        if open {
            return Err(RecordsError::RetrievalInProgress);
        }
        let sysid = parts
            .releases
            .paired_sysid(&key.device)
            .ok_or(RecordsError::DeviceNotPaired)?;
        release_guard(&parts.guard, sysid)
            .map_err(|reason| RecordsError::VehicleArmed { reason })?;
        self.verify(&key, generation, &held.files).await?;
        release_guard(&parts.guard, sysid)
            .map_err(|reason| RecordsError::VehicleArmed { reason })?;
        let listing = parts.listings.list(sysid).await;
        let precondition = precondition(listing, &key, generation, &held.files, unsettled)?;
        let release_id = self
            .write_intent(actor, &key, sysid, generation, held.files)
            .await?;
        let outcome = match release_guard(&parts.guard, sysid) {
            Err(reason) => Outcome::Armed(reason),
            Ok(()) => {
                self.send_release(sysid, &key, generation, precondition)
                    .await
            }
        };
        match self.write_outcome(release_id, outcome).await {
            Ok(Some(row)) => outcome.answer(row),
            unsaved => {
                if let Err(error) = unsaved {
                    tracing::error!(%error, release_id, "sortie release outcome not saved");
                }
                Err(RecordsError::ReleaseUnknown {
                    release_id,
                    reason: SortieReleaseReason::OutcomeUnsaved,
                })
            }
        }
    }

    /// Re-hashes and syncs every held file. A file missing or holding other bytes marks the
    /// archive so, and no later release passes until a retrieval repairs it.
    async fn verify(
        &self,
        key: &SortieKey,
        generation: NonZeroU64,
        files: &[SortieFile],
    ) -> Result<(), RecordsError> {
        let parts = self.parts();
        let generation_dir = parts.archive.generation_dir(key, generation);
        let files = files.to_vec();
        let checked = tokio::task::spawn_blocking(move || verify_archive(&generation_dir, &files))
            .await
            .map_err(|error| {
                tracing::error!(%error, "sortie release hashing failed");
                RecordsError::Storage
            })?;
        let Err(Unverified { path, problem }) = checked else {
            return Ok(());
        };
        let marked = match problem {
            VerifyProblem::Missing => Some(ArchiveState::FilesMissing),
            VerifyProblem::Size | VerifyProblem::Hash => Some(ArchiveState::HashMismatch),
            VerifyProblem::ArchiveState | VerifyProblem::Unsyncable => None,
        };
        if let Some(state) = marked {
            let key = key.clone();
            parts
                .store
                .write(Durability::Normal, move |tx| {
                    index::mark_archive(tx, &key, generation, state)
                })
                .await?;
        }
        Err(RecordsError::SortieNotVerified { path, problem })
    }

    /// Checks the index row is the one hashed and still `ok`, turns a leftover `pending` row of the
    /// key into `unknown`, and inserts this attempt's `pending` row with its audit row. Returns its
    /// id.
    async fn write_intent(
        &self,
        actor: &Actor,
        key: &SortieKey,
        sysid: Sysid,
        generation: NonZeroU64,
        files: Vec<SortieFile>,
    ) -> Result<i64, RecordsError> {
        let (actor, key) = (actor.clone(), key.clone());
        let now = unix_ms(SystemTime::now());
        self.parts()
            .store
            .write(Durability::Critical, move |tx| {
                let hashed = index::get(tx, &key)?.is_some_and(|held| {
                    held.row.generation == generation
                        && held.files == files
                        && held.row.archive == ArchiveState::Ok
                });
                if !hashed {
                    return Err(RecordsError::SortieChanged);
                }
                let (device, sortie) = (key.device.as_str(), key.sortie.as_str());
                let generation_value = generation_column(generation)?;
                tx.execute(
                    "UPDATE sortie_releases SET state = 'unknown', reason = 'outcome_unsaved'
                         WHERE device_id = ?1 AND sortie_id = ?2 AND state = 'pending'",
                    params![device, sortie],
                )
                .map_err(StoreError::from)?;
                let attempt: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) + 1 FROM sortie_releases
                             WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3",
                        params![device, sortie, generation_value],
                        |row| row.get(0),
                    )
                    .map_err(StoreError::from)?;
                let file_count = files.len();
                let total_bytes: u64 = files.iter().map(|file| file.bytes).sum();
                tx.execute(
                    "INSERT INTO sortie_releases (device_id, sortie_id, generation, sysid, state,
                         file_count, total_bytes, attempt, requested_by, requested_at_ms)
                     VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6, ?7, ?8, ?9)",
                    params![
                        device,
                        sortie,
                        generation_value,
                        sysid.get(),
                        i64::try_from(file_count).unwrap_or(i64::MAX),
                        i64::try_from(total_bytes).unwrap_or(i64::MAX),
                        attempt,
                        requested_by(&actor),
                        now
                    ],
                )
                .map_err(StoreError::from)?;
                let release_id = tx.last_insert_rowid();
                record_audit(
                    tx,
                    &actor,
                    RELEASE,
                    &format!("vehicle:{}", sysid.get()),
                    &serde_json::json!({
                        "sysid": sysid.get(),
                        "device_id": device,
                        "sortie_id": sortie,
                        "generation": generation.get(),
                        "file_count": file_count,
                        "total_bytes": total_bytes,
                        "release_id": release_id,
                        "attempt": attempt,
                    }),
                )
                .map_err(StoreError::from)?;
                Ok(release_id)
            })
            .await
    }

    /// Sends the DELETE to the device still paired to the checked sysid, and reads what it
    /// answered. A release at exactly the generation stands only once a listing from the same
    /// device confirms the sortie is gone.
    async fn send_release(
        &self,
        sysid: Sysid,
        key: &SortieKey,
        generation: NonZeroU64,
        precondition: Precondition,
    ) -> Outcome {
        let parts = self.parts();
        let answer = parts
            .releases
            .release(sysid, &key.device, &key.sortie, generation)
            .await;
        match answer {
            Ok(ReleaseAnswer::Released {
                generation: Some(named),
                reason,
                ..
            }) if named == generation => {
                let confirming = parts.listings.list(sysid).await;
                match absence(confirming, key, generation, precondition) {
                    Ok(()) => Outcome::Released(reason),
                    Err(reason) => Outcome::Unknown(reason),
                }
            }
            Ok(ReleaseAnswer::Released {
                generation,
                already: true,
                ..
            }) => Outcome::ReleasedElsewhere(generation),
            Ok(ReleaseAnswer::Released { already: false, .. }) => {
                Outcome::Unknown(SortieReleaseReason::AnswerInvalid)
            }
            Ok(ReleaseAnswer::GenerationMismatch { vehicle_generation }) => {
                Outcome::NewerGeneration(vehicle_generation)
            }
            Ok(ReleaseAnswer::LogPending) => Outcome::LogPending,
            Ok(ReleaseAnswer::NotFound) => Outcome::NotOnVehicle,
            Err(ReleaseCallError::NotPaired) => Outcome::NotPaired,
            Err(ReleaseCallError::Lost) => Outcome::Unknown(SortieReleaseReason::AnswerLost),
            Err(ReleaseCallError::Invalid) => Outcome::Unknown(SortieReleaseReason::AnswerInvalid),
        }
    }

    /// Writes the outcome on the attempt's own row while it is still `pending`, and reads the row
    /// back. `None` when the row was no longer `pending`.
    async fn write_outcome(
        &self,
        release_id: i64,
        outcome: Outcome,
    ) -> Result<Option<SortieRelease>, StoreError> {
        let (state, reason, vehicle_reason, vehicle_generation) = outcome.columns();
        let now = unix_ms(SystemTime::now());
        self.parts()
            .store
            .write(Durability::Critical, move |tx| {
                let vehicle_generation = vehicle_generation.map(generation_column).transpose()?;
                let changed = tx.execute(
                    "UPDATE sortie_releases SET state = ?2, reason = ?3, vehicle_reason = ?4,
                         vehicle_generation = ?5, answered_at_ms = ?6
                     WHERE id = ?1 AND state = 'pending'",
                    params![
                        release_id,
                        state.as_str(),
                        reason.map(SortieReleaseReason::as_str),
                        vehicle_reason.map(SortieReleaseVehicleReason::as_str),
                        vehicle_generation,
                        now
                    ],
                )?;
                if changed == 0 {
                    return Ok(None);
                }
                Ok(Some(tx.query_row(
                    &format!("{SELECT_RELEASES} WHERE id = ?1"),
                    [release_id],
                    release_row,
                )?))
            })
            .await
    }
}

/// The release guard: appendix B `SortieRelease`, `Maintenance`, on the sysid the device is
/// paired to now.
fn release_guard(guard: &ArmedGuard, sysid: Sysid) -> Result<(), BlockReason> {
    match guard.check(
        GuardSite::SortieRelease,
        &GuardScope::Vehicles(SysidSet::one(sysid)),
    ) {
        GuardDecision::Clear => Ok(()),
        GuardDecision::Blocked(blockers) => Err(blockers[0].reason),
    }
}

/// Re-hashes each held file through a read and write handle and syncs that same handle, then
/// syncs the generation's directories, so every byte the vehicle may delete is on this disk.
/// Windows syncs a file only through a handle that may write, so a read-only file is unsyncable.
fn verify_archive(generation_dir: &FsPath, files: &[SortieFile]) -> Result<(), Unverified> {
    // The generation, sortie and device directories and the archive root.
    let mut dirs: BTreeSet<PathBuf> = generation_dir
        .ancestors()
        .take(4)
        .map(FsPath::to_path_buf)
        .collect();
    for file in files {
        let target = generation_dir.join(&file.path);
        let refused = |problem| Unverified {
            path: Some(file.path.clone()),
            problem,
        };
        match file_len(&target) {
            None => return Err(refused(VerifyProblem::Missing)),
            Some(len) if len != file.bytes => return Err(refused(VerifyProblem::Size)),
            Some(_) => {}
        }
        let mut handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => refused(VerifyProblem::Missing),
                _ => refused(VerifyProblem::Unsyncable),
            })?;
        let hashed = sha256_of(&mut handle).map_err(|_| refused(VerifyProblem::Unsyncable))?;
        if hashed != file.sha256 {
            return Err(refused(VerifyProblem::Hash));
        }
        handle
            .sync_all()
            .map_err(|_| refused(VerifyProblem::Unsyncable))?;
        if let Some(parent) = target.parent() {
            dirs.extend(
                parent
                    .ancestors()
                    .take_while(|dir| dir.starts_with(generation_dir))
                    .map(FsPath::to_path_buf),
            );
        }
    }
    for dir in &dirs {
        sync_dir(dir).map_err(|_| Unverified {
            path: None,
            problem: VerifyProblem::Unsyncable,
        })?;
    }
    Ok(())
}

/// What the attempt's fresh listing allows. The DELETE may go when it offers exactly the held
/// generation, final, with the held files. On a retry after an unsettled attempt it may also go
/// when the listing read from the key's device without offering the sortie: the drone deletes only
/// a sortie it can still offer at exactly that generation.
fn precondition(
    listing: CompanionListing,
    key: &SortieKey,
    generation: NonZeroU64,
    files: &[SortieFile],
    unsettled: bool,
) -> Result<Precondition, RecordsError> {
    let CompanionListing::Paired { device, listing } = listing else {
        return Err(RecordsError::DeviceNotPaired);
    };
    let listing = listing.map_err(|error| match error {
        ListingError::Unreachable => RecordsError::CompanionUnreachable,
        _ => RecordsError::CompanionListingFailed,
    })?;
    if device != key.device {
        return Err(RecordsError::DeviceNotPaired);
    }
    let rejected = listing.rejected.len();
    let Some(offer) = listing
        .sorties
        .iter()
        .find(|offer| offer.sortie == key.sortie)
    else {
        if !unsettled {
            return Err(RecordsError::SortieNotOnVehicle);
        }
        return Ok(Precondition {
            offered: false,
            rejected,
        });
    };
    if offer.generation > generation {
        return Err(RecordsError::ReleaseRefusedNewerGeneration {
            held: generation.get(),
            vehicle: offer.generation.get(),
        });
    }
    if offer.generation < generation {
        return Err(RecordsError::ReleaseGenerationStale {
            held: generation.get(),
            requested: offer.generation.get(),
        });
    }
    if offer.state == OfferState::Closed {
        return Err(RecordsError::SortieLogPending);
    }
    let listed: HashSet<_> = offer.files.iter().map(file_identity).collect();
    if listed != files.iter().map(file_identity).collect() {
        return Err(RecordsError::SortiePartiallyDownloaded);
    }
    Ok(Precondition {
        offered: true,
        rejected,
    })
}

fn file_identity(file: &SortieFile) -> (&str, &str, u64) {
    (&file.path, &file.sha256, file.bytes)
}

/// Whether a listing read after the DELETE shows the sortie gone from the key's device. A refused
/// entry carries no id, so one that appeared since the precondition listing may be the sortie. On a
/// retry the precondition listing did not offer the sortie, so any entry refused there may be it,
/// and only fewer refused entries confirm.
fn absence(
    listing: CompanionListing,
    key: &SortieKey,
    generation: NonZeroU64,
    before: Precondition,
) -> Result<(), SortieReleaseReason> {
    let CompanionListing::Paired {
        device,
        listing: Ok(listing),
    } = listing
    else {
        return Err(SortieReleaseReason::Unconfirmed);
    };
    if device != key.device {
        return Err(SortieReleaseReason::Unconfirmed);
    }
    match listing
        .sorties
        .iter()
        .find(|offer| offer.sortie == key.sortie)
    {
        Some(offer) if offer.generation == generation => {
            return Err(SortieReleaseReason::VehicleStillLists);
        }
        Some(_) => return Err(SortieReleaseReason::Unconfirmed),
        None => {}
    }
    let after = listing.rejected.len();
    let confirmed = if before.offered {
        after <= before.rejected
    } else {
        after < before.rejected || (before.rejected == 0 && after == 0)
    };
    if confirmed {
        Ok(())
    } else {
        Err(SortieReleaseReason::Unconfirmed)
    }
}

/// The actor as the audit log names it.
pub(crate) fn requested_by(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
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
        (status = 409, description = "vehicle_armed, retrieval_in_progress, release_in_progress, sortie_deletion_in_progress, sortie_export_in_progress, sortie_import_in_progress, release_generation_stale, sortie_partially_downloaded, sortie_not_verified, release_refused_newer_generation, sortie_log_pending, sortie_changed or sortie_released_elsewhere"),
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
