//! Exporting held sorties to one signed `.simisortie` file and importing such files (spec REC-23).
//!
//! An export reserves every chosen sortie's slot, signs the manifest from the index, and streams
//! each file while hashing it. An import receives the file into `var/sortie-imports/`, verifies the
//! signature and every entry there, and only then commits each sortie through the staged rename
//! a retrieval uses, under the sortie's slot. Idempotency comes from the index, not a ledger.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body::Body as _;
use ops_api::Sysid;
use record_api::archive::{
    self, ArchiveError, ArchiveFile, ArchiveInputs, CameraBasis, CamerasJson, CapturesPart,
    ContextPart, ContextStatus, Exporter, GcsEventLine, MediaChoice, SortieInput, SortieJson,
    VerifiedArchive, WriteError,
};
use record_api::capture::{CalibrationFile, CaptureRecord, CaptureSet};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use simi_http::{Actor, BoxFuture, DomainError, EventKind, Role, record_audit};
use simi_store::rusqlite::{Connection, OptionalExtension, Transaction, params};
use simi_store::{Durability, StoreError};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};
use utoipa::{IntoParams, ToSchema};

pub use record_api::archive::{ArchivedCamera, Firmware, FlownPlan, MissionItem, PlanSource};

use crate::RecordsError;
use crate::capture_join::{self, Anchor, JoinInput};
use crate::index::{
    self, Archive, ArchiveState, DeviceId, Holding, IndexedSortie, SortieFile, SortieId, SortieKey,
    SortieKeyRef,
};
use crate::retrieval::{Refused, Retrievals, SlotHolder};

/// The staging directory under `var/`. Nothing else reads it; it is emptied at start.
pub const STAGING_DIR: &str = "sortie-imports";
/// An upload that sends nothing for this long is dropped (the world import's bound).
pub const UPLOAD_IDLE: Duration = Duration::from_secs(60);
/// An upload still running after this long is dropped.
pub const UPLOAD_TOTAL: Duration = Duration::from_secs(4 * 60 * 60);
/// An export whose client reads nothing for this long is dropped and frees its slots.
pub const EXPORT_WRITE_IDLE: Duration = Duration::from_secs(60);
/// Free space an import leaves on the volume `gcs.db` shares (`system_check.rs`'s floor).
pub const STORAGE_FLOOR_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The GCS key as an export needs it. The product wires `simi_identity::GcsIdentity`.
pub trait ArchiveSigner: Send + Sync + 'static {
    /// `gcs-…`, the exporter id the manifest names.
    fn gcs_id(&self) -> String;
    /// The DER certificate carrying the signing key.
    fn certificate_der(&self) -> Vec<u8>;
    /// Ed25519 over `simi-sortie-archive-v1\0` ‖ `manifest`.
    fn sign_manifest(&self, manifest: &[u8]) -> [u8; 64];
}

/// The GCS-side context an export adds to a sortie of this GCS's own vehicles.
pub trait ContextPort: Send + Sync + 'static {
    /// The cameras mounted on `sysid` now, each with its catalog revision spec. `None` when the
    /// fleet knows no mount for it.
    fn cameras(&self, sysid: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>>;
    /// The plan uploaded to `sysid` and flown between the times.
    fn flown_plan(
        &self,
        sysid: Sysid,
        armed_at_ms: i64,
        disarmed_at_ms: i64,
    ) -> BoxFuture<'_, FlownPlanAnswer>;
    /// [`ContextPort::flown_plan`] with the upload record it answers from, which the plan card
    /// names. A port that keeps no upload records names none.
    fn flown_upload(
        &self,
        sysid: Sysid,
        armed_at_ms: i64,
        disarmed_at_ms: i64,
    ) -> BoxFuture<'_, FlownUpload> {
        Box::pin(async move {
            FlownUpload {
                plan: self.flown_plan(sysid, armed_at_ms, disarmed_at_ms).await,
                upload_id: None,
            }
        })
    }
}

/// What [`ContextPort::flown_plan`] knows.
#[derive(Debug, Clone, PartialEq)]
pub enum FlownPlanAnswer {
    Flown(FlownPlan),
    NoPlan,
    Unavailable,
}

/// The flown plan and the id of the upload record it was sent in.
#[derive(Debug, Clone, PartialEq)]
pub struct FlownUpload {
    pub plan: FlownPlanAnswer,
    pub upload_id: Option<i64>,
}

/// How long one ask of the port may take before its answer is `Unavailable`. A lineage read asks
/// once per sortie it lists, and an export once per sortie it writes.
pub const FLOWN_PLAN_WAIT: Duration = Duration::from_secs(5);

/// The plan a sortie of this GCS's own vehicles flew, as the port knows it. A sortie without its
/// sysid or either end of its armed window cannot be asked about.
pub(crate) async fn own_flown_plan(
    context: &dyn ContextPort,
    row: &index::SortieIndexRow,
) -> FlownPlanAnswer {
    own_flown_upload(context, row).await.plan
}

/// [`own_flown_plan`] with its upload record.
pub(crate) async fn own_flown_upload(
    context: &dyn ContextPort,
    row: &index::SortieIndexRow,
) -> FlownUpload {
    let unavailable = FlownUpload {
        plan: FlownPlanAnswer::Unavailable,
        upload_id: None,
    };
    let (Some(sysid), Some(armed), Some(disarmed)) =
        (row.sysid, row.armed_at_ms, row.disarmed_at_ms)
    else {
        return unavailable;
    };
    match tokio::time::timeout(
        FLOWN_PLAN_WAIT,
        context.flown_upload(sysid, armed, disarmed),
    )
    .await
    {
        Ok(answer) => answer,
        Err(_) => {
            tracing::warn!(
                sysid = sysid.get(),
                armed,
                "the flown plan was not answered in time"
            );
            unavailable
        }
    }
}

/// Free bytes on the volume holding a path, `None` when it cannot be read.
pub type FreeSpace = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// Test points. `None` in the product.
pub trait ArchiveHooks: Send + Sync + 'static {
    /// Export: awaited before the bytes of each entry stream, `manifest.json` first. The
    /// `phase: started` audit row is committed before the first call.
    fn before_export_entry(&self, name: &str) -> BoxFuture<'static, ()>;
    /// Export: called once per export stream that started, after its last audit row committed and
    /// every slot it held was released.
    fn export_ended(&self);
    /// Import: awaited once the upload is in staging, before anything is verified.
    fn after_upload(&self) -> BoxFuture<'static, ()>;
    /// Import: awaited after a sortie's files were moved into its generation directory, before
    /// its commit transaction.
    fn before_import_commit(&self, key: &SortieKey) -> BoxFuture<'static, ()>;
    /// Import: called before each archive entry is written to staging. An error is that write
    /// failing, as on a full disk.
    fn staging_write(&self, name: &str) -> std::io::Result<()>;
}

/// The transfer bounds, [`UPLOAD_IDLE`], [`UPLOAD_TOTAL`] and [`EXPORT_WRITE_IDLE`] in the product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferLimits {
    pub upload_idle: Duration,
    pub upload_total: Duration,
    pub export_write_idle: Duration,
}

impl Default for TransferLimits {
    fn default() -> Self {
        TransferLimits {
            upload_idle: UPLOAD_IDLE,
            upload_total: UPLOAD_TOTAL,
            export_write_idle: EXPORT_WRITE_IDLE,
        }
    }
}

/// What [`SortieArchives::open`] needs.
pub struct ArchiveParts {
    /// The store, the archive and the sortie slots.
    pub retrievals: Retrievals,
    pub signer: Arc<dyn ArchiveSigner>,
    pub context: Arc<dyn ContextPort>,
    /// `var/sortie-imports`, on the archive's volume.
    pub staging: PathBuf,
    /// Written into each manifest as the exporter's software version.
    pub software_version: String,
    pub limits: TransferLimits,
    /// `None` reads the volume.
    pub free_space: Option<FreeSpace>,
    pub hooks: Option<Arc<dyn ArchiveHooks>>,
}

/// Exports and imports. Cheap to clone.
#[derive(Clone)]
pub struct SortieArchives {
    inner: Arc<Shared>,
}

struct Shared {
    parts: ArchiveParts,
    /// Held by the one import that may run.
    importing: tokio::sync::Mutex<()>,
}

impl SortieArchives {
    /// Empties the staging directory, which only an import that died midway leaves files in.
    pub async fn open(parts: ArchiveParts) -> std::io::Result<Self> {
        let staging = parts.staging.clone();
        blocking(move || {
            remove_dir_if_present(&staging);
            Ok(())
        })
        .await?;
        Ok(SortieArchives {
            inner: Arc::new(Shared {
                parts,
                importing: tokio::sync::Mutex::new(()),
            }),
        })
    }

    pub(crate) fn parts(&self) -> &ArchiveParts {
        &self.inner.parts
    }

    /// The port an export asks for a sortie's context, which lineage asks for its flown plan.
    pub fn context(&self) -> Arc<dyn ContextPort> {
        Arc::clone(&self.inner.parts.context)
    }

    fn free_space(&self, path: &Path) -> Option<u64> {
        match &self.parts().free_space {
            Some(free) => free(path),
            None => {
                let existing = path.ancestors().find(|dir| dir.is_dir())?;
                fs4::available_space(existing).ok()
            }
        }
    }
}

/// `POST /sorties/export`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortieExportRequest {
    /// 1 to 200 held sorties.
    pub keys: Vec<SortieKeyRef>,
    pub media: ExportMedia,
}

/// Which media to include. Every other file of each sortie is always included.
#[derive(Debug, Clone, Copy, Deserialize, ToSchema)]
pub struct ExportMedia {
    pub photos: bool,
    pub video: bool,
}

/// `POST /sorties/import` query.
#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct ImportQuery {
    /// The certificate fingerprint of a signer that is not this GCS, which an admin accepts.
    pub accept_signer: Option<String>,
    /// Imports a sortie this GCS deleted.
    #[serde(default)]
    pub include_deleted: bool,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SortieImport {
    /// sha256 of the uploaded file, lowercase hex.
    pub archive_sha256: String,
    pub signer: ImportSigner,
    pub results: Vec<SortieImportResult>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImportSigner {
    pub fingerprint: String,
    pub trust: SignerTrust,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SignerTrust {
    Own,
    Accepted,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SortieImportResult {
    pub device_id: String,
    pub sortie_id: String,
    pub generation: u64,
    pub outcome: ImportOutcome,
    /// Files of the archive a held generation does not hold and that were not added.
    pub files_not_added: u64,
    pub refusal: Option<ImportRefusal>,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImportOutcome {
    Indexed,
    Replaced,
    Repaired,
    Unchanged,
    Refused,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImportRefusal {
    pub code: String,
    #[schema(value_type = Object)]
    pub params: serde_json::Value,
}

/// Exports held sorties to one signed `.simisortie` file, streamed. Every chosen sortie stays
/// reserved until the stream ends, drops, or its client reads nothing for 60 s.
#[utoipa::path(post, path = "/sorties/export",
    request_body = SortieExportRequest,
    responses(
        (status = 200, description = "The archive", content_type = "application/zip"),
        (status = 400, description = "no_sorties_chosen, too_many_sorties or sortie_export_too_large"),
        (status = 404, description = "sortie_not_held with device_id and sortie_id"),
        (status = 409, description = "sortie_not_verified, retrieval_in_progress, release_in_progress, sortie_deletion_in_progress, sortie_export_in_progress or sortie_import_in_progress, each with device_id and sortie_id"),
    ))]
pub(crate) async fn export_sorties(
    State(archives): State<SortieArchives>,
    actor: Actor,
    Json(request): Json<SortieExportRequest>,
) -> Result<Response, RecordsError> {
    archives.export(actor, request).await
}

/// Imports a `.simisortie` file. Nothing is published before the signature and every entry
/// verified; each sortie then commits on its own and answers its outcome.
#[utoipa::path(post, path = "/sorties/import",
    params(ImportQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 200, body = SortieImport),
        (status = 400, description = "upload_incomplete"),
        (status = 403, description = "accept_signer named by an operator"),
        (status = 408, description = "upload_timeout"),
        (status = 409, description = "archive_signer_unknown, archive_import_running or gcs_storage_insufficient"),
        (status = 411, description = "no Content-Length"),
        (status = 413, description = "archive_too_large"),
        (status = 422, description = "archive_signature_invalid, archive_invalid, archive_version_unsupported or archive_corrupt"),
    ))]
pub(crate) async fn import_sorties(
    State(archives): State<SortieArchives>,
    actor: Actor,
    Query(query): Query<ImportQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<SortieImport>, RecordsError> {
    archives
        .import(actor, query, &headers, body)
        .await
        .map(Json)
}

const EXPORT: EventKind = EventKind::setting("records.sortie_export");
const IMPORT: EventKind = EventKind::setting("records.sortie_import");
/// The largest upload: every entry at its cap, with room for the ZIP's own headers.
const MAX_UPLOAD_BYTES: u64 = archive::MAX_TOTAL_BYTES + (4 << 30);
/// Bytes per frame of an export stream, and frames the stream may hold before its client reads.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_FRAMES: usize = 16;
/// The upload's name in staging. Entries go to `entries/` beside it under flat names.
const UPLOAD_FILE: &str = "upload.simisortie";
const ENTRIES_DIR: &str = "entries";

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|panic| Err(io::Error::other(panic.to_string())))
}

fn remove_dir_if_present(dir: &Path) {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, dir = %dir.display(), "sortie archive files kept"),
    }
}

fn is_admin(actor: &Actor) -> bool {
    matches!(actor, Actor::User { role, .. } if *role >= Role::Admin)
}

fn now_ms() -> i64 {
    crate::unix_ms(SystemTime::now())
}

fn origin(origin: crate::RecordOrigin) -> archive::Origin {
    match origin {
        crate::RecordOrigin::Real => archive::Origin::Real,
        crate::RecordOrigin::Sim => archive::Origin::Sim,
    }
}

pub(crate) fn record_origin(origin: archive::Origin) -> crate::RecordOrigin {
    match origin {
        archive::Origin::Real => crate::RecordOrigin::Real,
        archive::Origin::Sim => crate::RecordOrigin::Sim,
    }
}

fn end_reason(end: index::EndReason) -> archive::EndReason {
    match end {
        index::EndReason::Disarm => archive::EndReason::Disarm,
        index::EndReason::DisarmUnseen => archive::EndReason::DisarmUnseen,
        index::EndReason::Unknown => archive::EndReason::Unknown,
    }
}

fn index_end(end: archive::EndReason) -> index::EndReason {
    match end {
        archive::EndReason::Disarm => index::EndReason::Disarm,
        archive::EndReason::DisarmUnseen => index::EndReason::DisarmUnseen,
        archive::EndReason::Unknown => index::EndReason::Unknown,
    }
}

fn holding(holding: Holding) -> archive::Holding {
    match holding {
        Holding::All => archive::Holding::All,
        Holding::Some => archive::Holding::Some,
    }
}

fn archive_file(file: &SortieFile) -> ArchiveFile {
    ArchiveFile {
        path: file.path.clone(),
        role: file.role.clone(),
        sha256: file.sha256.clone(),
        bytes: file.bytes,
    }
}

fn status(status: ContextStatus) -> ContextPart {
    ContextPart { status }
}

/// Whether an export with `media` carries a file of `role`. Every role but the two media roles
/// always goes.
fn chosen(media: ExportMedia, role: &str) -> bool {
    match role {
        "capture" => media.photos,
        "video" => media.video,
        _ => true,
    }
}

/// What an imported sortie carried, as `sortie_context` keeps it.
struct StoredContext {
    sortie: SortieJson,
    gcs_events: Option<Vec<GcsEventLine>>,
    cameras: Option<CamerasJson>,
    flown_plan: Option<FlownPlan>,
    captures: Option<CaptureSet>,
}

/// One held sortie an export reads, with the context an import left, or the GCS events of its
/// window and the clock anchors its capture join reads.
struct ExportSource {
    held: IndexedSortie,
    stored: Option<StoredContext>,
    events: Vec<GcsEventLine>,
    anchors: Vec<Anchor>,
}

/// How far before arming and after disarming an export reads the sysid's clock anchors: the
/// anchor log writes one a minute, and a short sortie may fall between two.
pub const ANCHOR_READ_MARGIN_MS: i64 = 10 * 60 * 1000;

fn unreadable(column: &'static str) -> StoreError {
    StoreError::from(simi_store::rusqlite::Error::FromSqlConversionFailure(
        0,
        simi_store::rusqlite::types::Type::Text,
        format!("sortie_context.{column} holds a value this build does not read").into(),
    ))
}

fn parse_text<T: serde::de::DeserializeOwned>(
    text: Option<String>,
    column: &'static str,
) -> Result<Option<T>, StoreError> {
    text.map(|text| serde_json::from_str(&text).map_err(|_| unreadable(column)))
        .transpose()
}

pub(crate) fn parse_events(text: &str) -> Option<Vec<GcsEventLine>> {
    text.lines()
        .map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The record lines of a `captures.jsonl`, `None` when one does not parse.
fn parse_captures(text: &str) -> Option<Vec<CaptureRecord>> {
    text.lines()
        .map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// `sortie.json` as an import kept it: the current form, or a v1 one without captures.
fn parse_stored_sortie(text: &str) -> Option<SortieJson> {
    SortieJson::from_slice(text.as_bytes(), archive::VERSION)
        .or_else(|_| SortieJson::from_slice(text.as_bytes(), 1))
        .ok()
}

fn stored_context(
    conn: &Connection,
    key: &SortieKey,
    generation: NonZeroU64,
) -> Result<Option<StoredContext>, StoreError> {
    let row = conn
        .query_row(
            "SELECT sortie_json, gcs_events, cameras, flown_plan, captures, calibrations
             FROM sortie_context WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3",
            params![
                key.device.as_str(),
                key.sortie.as_str(),
                index::generation_column(generation)?
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((sortie, events, cameras, plan, captures, calibrations)) = row else {
        return Ok(None);
    };
    let gcs_events = match events {
        Some(text) => Some(parse_events(&text).ok_or_else(|| unreadable("gcs_events"))?),
        None => None,
    };
    let records = match captures {
        Some(text) => Some(parse_captures(&text).ok_or_else(|| unreadable("captures"))?),
        None => None,
    };
    let calibrations: Option<Vec<CalibrationFile>> = parse_text(calibrations, "calibrations")?;
    let captures = records.map(|records| CaptureSet {
        records,
        calibrations: calibrations.unwrap_or_default(),
    });
    Ok(Some(StoredContext {
        sortie: parse_stored_sortie(&sortie).ok_or_else(|| unreadable("sortie_json"))?,
        gcs_events,
        cameras: parse_text(cameras, "cameras")?,
        flown_plan: parse_text(plan, "flown_plan")?,
        captures,
    }))
}

/// The `clock_anchor` events of `sysid` logged between the times, in time order. A row whose
/// params do not read is no anchor.
pub(crate) fn window_anchors(
    conn: &Connection,
    sysid: Sysid,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<Anchor>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT params_json FROM gcs_events
         WHERE sysid = ?1 AND kind = 'clock_anchor' AND at_wall BETWEEN ?2 AND ?3
         ORDER BY at_wall, at_mono, id",
    )?;
    let rows = statement.query_map(params![sysid.get(), from_ms, to_ms], |row| {
        row.get::<_, String>(0)
    })?;
    let mut anchors = Vec::new();
    for row in rows {
        let params: serde_json::Value = serde_json::from_str(&row?).unwrap_or_default();
        let anchor = (|| {
            Some(Anchor {
                fc_boot_ns: params.get("fc_boot_ns")?.as_u64()?,
                utc_ns: params.get("utc_ns")?.as_i64()?,
                sigma_ns: params.get("sigma_ns")?.as_u64()?,
            })
        })();
        anchors.extend(anchor);
    }
    Ok(anchors)
}

/// The GCS events of `sysid` inside the window, in time order.
pub(crate) fn window_events(
    conn: &Connection,
    sysid: Sysid,
    armed_at_ms: i64,
    disarmed_at_ms: i64,
) -> Result<Vec<GcsEventLine>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT at_wall, kind, origin, params_json FROM gcs_events
         WHERE sysid = ?1 AND at_wall BETWEEN ?2 AND ?3 ORDER BY at_wall, at_mono, id",
    )?;
    let rows = statement.query_map(params![sysid.get(), armed_at_ms, disarmed_at_ms], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (at_wall, kind, event_origin, params_json) = row?;
        let event_origin = crate::RecordOrigin::parse(&event_origin)
            .ok_or_else(|| unreadable("gcs_events.origin"))?;
        events.push(GcsEventLine {
            at_wall,
            kind,
            origin: origin(event_origin),
            params: serde_json::from_str(&params_json)
                .map_err(|_| unreadable("gcs_events.params_json"))?,
        });
    }
    Ok(events)
}

/// Why an export stream stopped writing to its client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamStop {
    ClientGone,
    WriteIdle,
}

impl std::fmt::Display for StreamStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StreamStop::ClientGone => "client_gone",
            StreamStop::WriteIdle => "write_idle",
        })
    }
}

impl std::error::Error for StreamStop {}

/// The writer thread's output: each write becomes one frame of the response body. A client that
/// reads nothing for `idle` stops it, and after the first failure every write fails at once.
struct ChannelWriter {
    frames: mpsc::Sender<Result<Bytes, io::Error>>,
    runtime: tokio::runtime::Handle,
    idle: Duration,
    stopped: Option<StreamStop>,
}

impl Write for ChannelWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let stop = |stop: StreamStop| {
            let kind = match stop {
                StreamStop::ClientGone => io::ErrorKind::BrokenPipe,
                StreamStop::WriteIdle => io::ErrorKind::TimedOut,
            };
            io::Error::new(kind, stop)
        };
        if let Some(stopped) = self.stopped {
            return Err(stop(stopped));
        }
        let frame = Ok(Bytes::copy_from_slice(bytes));
        let (idle, frames) = (self.idle, &self.frames);
        let sent = self
            .runtime
            .block_on(async move { tokio::time::timeout(idle, frames.send(frame)).await });
        let stopped = match sent {
            Ok(Ok(())) => return Ok(bytes.len()),
            Ok(Err(_)) => StreamStop::ClientGone,
            Err(_) => StreamStop::WriteIdle,
        };
        self.stopped = Some(stopped);
        Err(stop(stopped))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The response body of an export, fed by the writer thread.
struct ExportBody {
    frames: mpsc::Receiver<Result<Bytes, io::Error>>,
}

impl http_body::Body for ExportBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, io::Error>>> {
        self.frames
            .poll_recv(cx)
            .map(|frame| frame.map(|frame| frame.map(http_body::Frame::data)))
    }
}

/// How an export stream ended, as its last audit row says.
enum StreamEnd {
    Completed,
    Aborted {
        reason: &'static str,
        /// The sortie whose file changed under the stream, and what the archive now holds.
        mark: Option<(String, ArchiveState)>,
    },
}

fn stream_end(written: Result<(), WriteError>) -> StreamEnd {
    let aborted = |reason, mark| StreamEnd::Aborted { reason, mark };
    match written {
        Ok(()) => StreamEnd::Completed,
        Err(WriteError::FileChanged { name }) => {
            aborted("file_changed", Some((name, ArchiveState::HashMismatch)))
        }
        Err(WriteError::FileUnreadable { name, error }) => {
            let mark = (error.kind() == io::ErrorKind::NotFound)
                .then_some((name, ArchiveState::FilesMissing));
            aborted("file_changed", mark)
        }
        Err(WriteError::Io(error)) => {
            let stop = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<StreamStop>())
                .copied();
            match stop {
                Some(StreamStop::WriteIdle) => aborted("write_idle", None),
                _ => aborted("client_gone", None),
            }
        }
        Err(WriteError::Invalid { reason }) => {
            tracing::error!(
                reason = reason.as_str(),
                "export inputs refused by the writer"
            );
            aborted("file_changed", None)
        }
    }
}

/// What one export streams, moved to its writer thread.
struct ExportJob {
    inputs: ArchiveInputs,
    archive: Archive,
    signer: Arc<dyn ArchiveSigner>,
    certificate: Vec<u8>,
    hooks: Option<Arc<dyn ArchiveHooks>>,
    runtime: tokio::runtime::Handle,
    output: ChannelWriter,
}

impl ExportJob {
    /// Writes the archive. A stream that stops short ends its body with an error, so the client
    /// never takes the bytes for a whole archive.
    fn run(self) -> Result<(), WriteError> {
        let ExportJob {
            inputs,
            archive,
            signer,
            certificate,
            hooks,
            runtime,
            output,
        } = self;
        let errors = output.frames.clone();
        let files = |sortie: &SortieJson, file: &ArchiveFile| -> io::Result<Box<dyn Read + Send>> {
            let dir = archive
                .root()
                .join(&sortie.device_id)
                .join(&sortie.sortie_id)
                .join(format!("g{}", sortie.generation));
            Ok(Box::new(std::fs::File::open(dir.join(&file.path))?))
        };
        let before_entry = |name: &str| {
            if let Some(hooks) = &hooks {
                runtime.block_on(hooks.before_export_entry(name));
            }
        };
        let written = archive::write_observed(
            &inputs,
            files,
            &certificate,
            |manifest| signer.sign_manifest(manifest),
            before_entry,
            io::BufWriter::with_capacity(STREAM_CHUNK_BYTES, output),
        )
        .and_then(|out| {
            out.into_inner()
                .map_err(|error| WriteError::Io(error.into_error()))
        });
        if written.is_err() {
            let _ = errors.try_send(Err(io::Error::other("the export stopped short")));
        }
        written.map(drop)
    }
}

/// The sortie each entry prefix of an export belongs to, with its generation.
type Prefixes = Vec<(String, SortieKey, NonZeroU64)>;

impl SortieArchives {
    async fn export(
        &self,
        actor: Actor,
        request: SortieExportRequest,
    ) -> Result<Response, RecordsError> {
        if request.keys.is_empty() {
            return Err(RecordsError::NoSortiesChosen);
        }
        if request.keys.len() > archive::MAX_SORTIES {
            return Err(RecordsError::TooManySorties {
                max: archive::MAX_SORTIES,
            });
        }
        let mut requested: Vec<SortieKeyRef> = Vec::new();
        for key in request.keys {
            if !requested.contains(&key) {
                requested.push(key);
            }
        }
        let keys: Vec<Option<SortieKey>> = requested
            .iter()
            .map(|key| {
                Some(SortieKey {
                    device: DeviceId::parse(&key.device_id)?,
                    sortie: SortieId::parse(&key.sortie_id)?,
                })
            })
            .collect();
        let retrievals = &self.parts().retrievals;
        let store = &retrievals.parts().store;
        let read_keys = keys.clone();
        let held = store
            .read(move |conn| {
                read_keys
                    .iter()
                    .map(|key| key.as_ref().map_or(Ok(None), |key| index::get(conn, key)))
                    .collect::<Result<Vec<_>, StoreError>>()
            })
            .await?;
        let mut guards = Vec::with_capacity(keys.len());
        for ((key_ref, key), held) in requested.iter().zip(&keys).zip(&held) {
            let (Some(key), Some(held)) = (key, held) else {
                return Err(RecordsError::for_sortie(
                    key_ref,
                    RecordsError::SortieNotHeld,
                ));
            };
            if held.row.archive != ArchiveState::Ok {
                return Err(RecordsError::for_sortie(
                    key_ref,
                    RecordsError::SortieNotVerified {
                        path: None,
                        problem: crate::VerifyProblem::ArchiveState,
                    },
                ));
            }
            let guard = retrievals
                .reserve(key, SlotHolder::Export)
                .map_err(|refused| RecordsError::for_sortie(key_ref, refused.into()))?;
            guards.push(guard);
        }
        let held_keys: Vec<SortieKey> = keys.into_iter().flatten().collect();
        let sources = store
            .read(move |conn| {
                let mut sources = Vec::with_capacity(held_keys.len());
                for key in &held_keys {
                    let Some(held) = index::get(conn, key)? else {
                        return Ok(Err(key.clone()));
                    };
                    let row = &held.row;
                    let stored = stored_context(conn, key, row.generation)?;
                    let (events, anchors) = match (row.sysid, row.armed_at_ms, row.disarmed_at_ms) {
                        (Some(sysid), Some(armed), Some(disarmed)) if stored.is_none() => (
                            window_events(conn, sysid, armed, disarmed)?,
                            window_anchors(
                                conn,
                                sysid,
                                armed.saturating_sub(ANCHOR_READ_MARGIN_MS),
                                disarmed.saturating_add(ANCHOR_READ_MARGIN_MS),
                            )?,
                        ),
                        _ => (Vec::new(), Vec::new()),
                    };
                    sources.push(ExportSource {
                        held,
                        stored,
                        events,
                        anchors,
                    });
                }
                Ok::<_, StoreError>(Ok(sources))
            })
            .await?;
        let sources = sources.map_err(|key| {
            let key_ref = SortieKeyRef {
                device_id: key.device.to_string(),
                sortie_id: key.sortie.to_string(),
            };
            RecordsError::for_sortie(&key_ref, RecordsError::SortieNotHeld)
        })?;
        for source in &sources {
            if source.held.row.archive != ArchiveState::Ok {
                let key_ref = SortieKeyRef {
                    device_id: source.held.row.key.device.to_string(),
                    sortie_id: source.held.row.key.sortie.to_string(),
                };
                return Err(RecordsError::for_sortie(
                    &key_ref,
                    RecordsError::SortieNotVerified {
                        path: None,
                        problem: crate::VerifyProblem::ArchiveState,
                    },
                ));
            }
        }

        let mut sorties = Vec::with_capacity(sources.len());
        for source in sources {
            sorties.push(self.sortie_input(source, request.media).await);
        }
        let entries: u64 = sorties
            .iter()
            .map(|input| {
                let context = &input.sortie.context;
                let included = [context.gcs_events, context.cameras, context.flown_plan]
                    .iter()
                    .filter(|part| part.status == ContextStatus::Included)
                    .count();
                let captures = input
                    .captures
                    .as_ref()
                    .map_or(0, |captures| 1 + captures.calibrations.len());
                (1 + included + captures + input.sortie.files.len()) as u64
            })
            .sum();
        let bytes: u64 = sorties
            .iter()
            .flat_map(|input| &input.sortie.files)
            .map(|file| file.bytes)
            .fold(0, u64::saturating_add);

        let export_id = export_id()?;
        let signer = Arc::clone(&self.parts().signer);
        let inputs = ArchiveInputs {
            export_id: export_id.clone(),
            created_at_ms: now_ms(),
            exporter: Exporter {
                gcs_id: signer.gcs_id(),
                software_version: self.parts().software_version.clone(),
            },
            media: MediaChoice {
                photos: request.media.photos,
                video: request.media.video,
            },
            sorties,
        };
        match archive::check(&inputs) {
            Ok(()) => {}
            Err(archive::InvalidReason::TooLarge) => {
                return Err(RecordsError::SortieExportTooLarge { entries, bytes });
            }
            Err(reason) => {
                tracing::error!(?reason, "the index gave export inputs the archive refuses");
                return Err(RecordsError::Storage);
            }
        }
        let prefixes: Prefixes = inputs
            .sorties
            .iter()
            .filter_map(|input| {
                let sortie = &input.sortie;
                let key = SortieKey {
                    device: DeviceId::parse(&sortie.device_id)?,
                    sortie: SortieId::parse(&sortie.sortie_id)?,
                };
                Some((sortie.prefix(), key, NonZeroU64::new(sortie.generation)?))
            })
            .collect();
        let audit = ExportAudit::new(&export_id, &inputs, request.media);

        let (frames, receiver) = mpsc::channel(STREAM_FRAMES);
        let job = ExportJob {
            inputs,
            archive: retrievals.parts().archive.clone(),
            certificate: signer.certificate_der(),
            signer,
            hooks: self.parts().hooks.clone(),
            runtime: tokio::runtime::Handle::current(),
            output: ChannelWriter {
                frames,
                runtime: tokio::runtime::Handle::current(),
                idle: self.parts().limits.export_write_idle,
                stopped: None,
            },
        };
        let (go, start) = oneshot::channel::<()>();
        let (done, written) = oneshot::channel();
        std::thread::Builder::new()
            .name("sortie-export".to_owned())
            .spawn(move || {
                if start.blocking_recv().is_ok() {
                    let _ = done.send(job.run());
                }
            })
            .map_err(|error| {
                tracing::error!(%error, "export thread not started");
                RecordsError::Storage
            })?;
        let started = audit.row("started", None);
        let actor_started = actor.clone();
        store
            .write(Durability::Normal, move |tx| {
                record_audit(tx, &actor_started, EXPORT, &started.0, &started.1)
                    .map_err(StoreError::from)
            })
            .await?;
        let _ = go.send(());
        let archives = self.clone();
        tokio::spawn(async move {
            let written = written.await.unwrap_or_else(|_| {
                Err(WriteError::Io(io::Error::other("the export thread ended")))
            });
            archives
                .end_export(actor, audit, prefixes, stream_end(written))
                .await;
            drop(guards);
            if let Some(hooks) = &archives.parts().hooks {
                hooks.export_ended();
            }
        });
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/zip")
            .header(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"sorties-{export_id}.simisortie\""),
            )
            .body(Body::new(ExportBody { frames: receiver }))
            .unwrap_or_else(|_| RecordsError::Storage.into_response()))
    }

    /// The last audit row of a stream, with the mark of a sortie whose file changed under it.
    async fn end_export(
        &self,
        actor: Actor,
        audit: ExportAudit,
        prefixes: Prefixes,
        end: StreamEnd,
    ) {
        let (row, mark) = match end {
            StreamEnd::Completed => (audit.row("completed", None), None),
            StreamEnd::Aborted { reason, mark } => {
                let mark = mark.and_then(|(name, state)| {
                    prefixes
                        .iter()
                        .find(|(prefix, _, _)| name.starts_with(prefix.as_str()))
                        .map(|(_, key, generation)| (key.clone(), *generation, state))
                });
                (audit.row("aborted", Some(reason)), mark)
            }
        };
        let written = self
            .parts()
            .retrievals
            .parts()
            .store
            .write(Durability::Normal, move |tx| {
                if let Some((key, generation, state)) = &mark {
                    index::mark_archive(tx, key, *generation, *state)?;
                }
                record_audit(tx, &actor, EXPORT, &row.0, &row.1).map_err(StoreError::from)
            })
            .await;
        if let Err(error) = written {
            tracing::error!(%error, export_id = audit.export_id, "export end not recorded");
        }
    }

    /// One sortie as an export lists it: its held files the media choice takes, the rest as
    /// omitted, and its source fields and context from its import or from this GCS.
    async fn sortie_input(&self, source: ExportSource, media: ExportMedia) -> SortieInput {
        let ExportSource {
            held,
            stored,
            events,
            anchors,
        } = source;
        let row = &held.row;
        let files: Vec<ArchiveFile> = held
            .files
            .iter()
            .filter(|file| chosen(media, &file.role))
            .map(archive_file)
            .collect();
        let mut omitted: BTreeMap<String, ArchiveFile> = held
            .files
            .iter()
            .filter(|file| !chosen(media, &file.role))
            .map(|file| (file.path.clone(), archive_file(file)))
            .collect();
        let held_paths: HashSet<&str> = held.files.iter().map(|file| file.path.as_str()).collect();
        let base = |origin,
                    source_sysid,
                    armed_at_ms,
                    disarmed_at_ms,
                    end_reason,
                    holding_at_source,
                    context| SortieJson {
            device_id: row.key.device.to_string(),
            sortie_id: row.key.sortie.to_string(),
            generation: row.generation.get(),
            origin,
            source_sysid,
            armed_at_ms,
            disarmed_at_ms,
            end_reason,
            holding_at_source,
            files: files.clone(),
            omitted: Vec::new(),
            context,
        };
        if let Some(stored) = stored {
            let source = &stored.sortie;
            for file in source.files.iter().chain(&source.omitted) {
                if !held_paths.contains(file.path.as_str()) {
                    omitted
                        .entry(file.path.clone())
                        .or_insert_with(|| file.clone());
                }
            }
            let mut sortie = base(
                source.origin,
                source.source_sysid,
                source.armed_at_ms,
                source.disarmed_at_ms,
                source.end_reason,
                source.holding_at_source,
                source.context.clone(),
            );
            sortie.omitted = omitted.into_values().collect();
            let captures = stored
                .captures
                .filter(|_| sortie.context.captures.status == ContextStatus::Included);
            return SortieInput {
                sortie,
                gcs_events: stored.gcs_events,
                cameras: stored.cameras,
                flown_plan: stored.flown_plan,
                captures,
            };
        }
        let context = self.parts().context.as_ref();
        let gcs_events = (!events.is_empty()).then_some(events);
        let cameras = match row.sysid {
            Some(sysid) => context.cameras(sysid).await,
            None => None,
        };
        let flown = own_flown_upload(context, row).await;
        let (captures_status, captures) = self
            .join_captures(
                &held,
                cameras.clone().unwrap_or_default(),
                anchors,
                flown.upload_id,
            )
            .await;
        let (cameras_status, cameras) = match cameras {
            None => (ContextStatus::Unavailable, None),
            Some(cameras) if cameras.is_empty() => (ContextStatus::Absent, None),
            Some(cameras) => (
                ContextStatus::Included,
                Some(CamerasJson {
                    basis: CameraBasis::MountedAtExport,
                    cameras,
                }),
            ),
        };
        let (plan_status, flown_plan) = match flown.plan {
            FlownPlanAnswer::Flown(plan) => (ContextStatus::Included, Some(plan)),
            FlownPlanAnswer::NoPlan => (ContextStatus::Absent, None),
            FlownPlanAnswer::Unavailable => (ContextStatus::Unavailable, None),
        };
        let events_status = if gcs_events.is_some() {
            ContextStatus::Included
        } else {
            ContextStatus::Absent
        };
        let mut sortie = base(
            origin(row.origin),
            row.sysid.map(Sysid::get),
            row.armed_at_ms,
            row.disarmed_at_ms,
            end_reason(row.end),
            holding(row.holding),
            archive::SortieContext {
                gcs_events: status(events_status),
                cameras: status(cameras_status),
                flown_plan: status(plan_status),
                captures: CapturesPart {
                    status: captures_status,
                    calibrations: captures.as_ref().map_or_else(Vec::new, |captures| {
                        captures
                            .calibrations
                            .iter()
                            .map(|calibration| calibration.name.clone())
                            .collect()
                    }),
                },
            },
        );
        sortie.omitted = omitted.into_values().collect();
        SortieInput {
            sortie,
            gcs_events,
            cameras,
            flown_plan,
            captures,
        }
    }

    /// The capture records of an own sortie, joined on a blocking thread. A sortie without
    /// photos has none; a join that fails or passes the caps leaves them `unavailable`, and the
    /// export goes on.
    async fn join_captures(
        &self,
        held: &IndexedSortie,
        cameras: Vec<ArchivedCamera>,
        anchors: Vec<Anchor>,
        flown_upload_id: Option<i64>,
    ) -> (ContextStatus, Option<CaptureSet>) {
        let dir = self
            .parts()
            .retrievals
            .parts()
            .archive
            .generation_dir(&held.row.key, held.row.generation);
        let input = JoinInput {
            sortie: held.clone(),
            dir,
            cameras,
            anchors,
            flown_upload_id,
        };
        let joined = tokio::task::spawn_blocking(move || capture_join::join(&input)).await;
        match joined {
            Ok(Ok(set)) if set.records.is_empty() => (ContextStatus::Absent, None),
            Ok(Ok(set)) => (ContextStatus::Included, Some(set)),
            Ok(Err(error)) => {
                tracing::warn!(sortie = %held.row.key.sortie, ?error, "capture records unavailable");
                (ContextStatus::Unavailable, None)
            }
            Err(error) => {
                tracing::error!(%error, "the capture join stopped");
                (ContextStatus::Unavailable, None)
            }
        }
    }
}

/// 32 lowercase hex digits from the OS.
fn export_id() -> Result<String, RecordsError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| {
        tracing::error!(%error, "no export id");
        RecordsError::Storage
    })?;
    Ok(hex(&bytes))
}

/// The audit rows of one export stream: the same keys, sysids and media in each, and the phase.
struct ExportAudit {
    export_id: String,
    sysids: Vec<u8>,
    keys: Vec<serde_json::Value>,
    media: ExportMedia,
}

impl ExportAudit {
    fn new(export_id: &str, inputs: &ArchiveInputs, media: ExportMedia) -> ExportAudit {
        let sysids: BTreeSet<u8> = inputs
            .sorties
            .iter()
            .filter_map(|input| input.sortie.source_sysid)
            .collect();
        ExportAudit {
            export_id: export_id.to_owned(),
            sysids: sysids.into_iter().collect(),
            keys: inputs
                .sorties
                .iter()
                .map(|input| {
                    let sortie = &input.sortie;
                    serde_json::json!({
                        "device_id": sortie.device_id,
                        "sortie_id": sortie.sortie_id,
                        "generation": sortie.generation,
                    })
                })
                .collect(),
            media,
        }
    }

    /// The target and params of the row for `phase`.
    fn row(&self, phase: &str, reason: Option<&str>) -> (String, serde_json::Value) {
        let mut params = serde_json::json!({
            "phase": phase,
            "export_id": self.export_id,
            "sysids": self.sysids,
            "keys": self.keys,
            "media": {"photos": self.media.photos, "video": self.media.video},
        });
        if let Some(reason) = reason {
            params["reason"] = serde_json::json!(reason);
        }
        (format!("export:{}", self.export_id), params)
    }
}

/// What an import verified, shared by each sortie's commit.
struct Verified {
    archive_sha256: String,
    signer: ImportSigner,
    /// Each sortie's `sortie.json` and context file texts, in manifest order.
    sorties: Vec<Offered>,
    entries_dir: PathBuf,
}

/// One sortie of a verified archive.
struct Offered {
    sortie: SortieJson,
    sortie_text: String,
    gcs_events: Option<String>,
    cameras: Option<String>,
    flown_plan: Option<String>,
    /// `captures.jsonl` verbatim, and the calibration files as one JSON array.
    captures: Option<(String, String)>,
}

/// The flat staging name of an entry, so no archive name is ever a path.
fn staged_name(name: &str) -> String {
    hex(&Sha256::digest(name.as_bytes())[..16])
}

fn is_out_of_space(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

fn archive_error(error: ArchiveError) -> RecordsError {
    match error {
        ArchiveError::Invalid { reason } => RecordsError::ArchiveInvalid {
            reason: reason.as_str(),
        },
        ArchiveError::NotThisFormat => RecordsError::ArchiveInvalid {
            reason: "not_this_format",
        },
        ArchiveError::UnsupportedVersion { version, max } => {
            RecordsError::ArchiveVersionUnsupported { version, max }
        }
        ArchiveError::SignatureInvalid => RecordsError::ArchiveSignatureInvalid,
        ArchiveError::EntryCorrupt { name } => RecordsError::ArchiveCorrupt { entry: name },
        ArchiveError::Output { .. } => RecordsError::Storage,
    }
}

/// How an import treats one sortie, decided from the index under its slot.
#[derive(Debug)]
enum Decision {
    Refuse(ImportRefusal),
    Unchanged {
        files_not_added: u64,
    },
    /// Publishes the archive's generation, replacing the held one if any.
    Publish {
        replacing: Option<NonZeroU64>,
    },
    /// Republishes the index-named paths the archive holds, then rehashes every file.
    Repair {
        files_not_added: u64,
    },
}

fn refusal(code: &str, params: serde_json::Value) -> Decision {
    Decision::Refuse(ImportRefusal {
        code: code.to_owned(),
        params,
    })
}

/// The design's rules (REC-23): a deleted sortie returns only when asked, an older generation
/// never replaces a newer one, the same generation never gains or changes a file, a damaged one
/// is repaired, and a newer one never drops a file the source left out.
fn decide(
    held: Option<&IndexedSortie>,
    tombstone: Option<(i64, i64)>,
    offered: &SortieJson,
    include_deleted: bool,
) -> Decision {
    let Some(held) = held else {
        return match tombstone {
            Some((deleted_at_ms, generation)) if !include_deleted => refusal(
                "sortie_was_deleted",
                serde_json::json!({"deleted_at_ms": deleted_at_ms, "generation": generation}),
            ),
            _ => Decision::Publish { replacing: None },
        };
    };
    let held_generation = held.row.generation.get();
    match held_generation.cmp(&offered.generation) {
        std::cmp::Ordering::Greater => refusal(
            "sortie_generation_regressed",
            serde_json::json!({
                "held_generation": held_generation,
                "offered_generation": offered.generation,
            }),
        ),
        std::cmp::Ordering::Equal => {
            let named: HashMap<&str, &str> = held
                .files
                .iter()
                .map(|file| (file.path.as_str(), file.sha256.as_str()))
                .collect();
            if let Some(conflict) = offered.files.iter().find(|file| {
                named
                    .get(file.path.as_str())
                    .is_some_and(|sha256| *sha256 != file.sha256)
            }) {
                return refusal(
                    "archive_conflicts_held",
                    serde_json::json!({"path": conflict.path}),
                );
            }
            let files_not_added = offered
                .files
                .iter()
                .filter(|file| !named.contains_key(file.path.as_str()))
                .count() as u64;
            if held.row.archive == ArchiveState::Ok {
                Decision::Unchanged { files_not_added }
            } else {
                Decision::Repair { files_not_added }
            }
        }
        std::cmp::Ordering::Less => {
            let dropped: Vec<&SortieFile> = held
                .files
                .iter()
                .filter(|file| {
                    offered
                        .omitted
                        .iter()
                        .any(|left| left.path == file.path && left.sha256 == file.sha256)
                })
                .collect();
            match dropped.first() {
                Some(first) => refusal(
                    "archive_omits_held_files",
                    serde_json::json!({"path": first.path, "count": dropped.len()}),
                ),
                None => Decision::Publish {
                    replacing: Some(held.row.generation),
                },
            }
        }
    }
}

/// What the index says of a sortie at the start of its commit.
struct Standing {
    held: Option<IndexedSortie>,
    open_job: bool,
    tombstone: Option<(i64, i64)>,
}

fn standing(conn: &Connection, key: &SortieKey) -> Result<Standing, StoreError> {
    let open_job = crate::retrieval::open_jobs(conn)?
        .iter()
        .any(|(job, _, _)| job.shares_directory(key));
    let tombstone = conn
        .query_row(
            "SELECT deleted_at_ms, generation FROM sortie_deletions
             WHERE device_id = ?1 AND sortie_id = ?2 ORDER BY id DESC LIMIT 1",
            params![key.device.as_str(), key.sortie.as_str()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    Ok(Standing {
        held: index::get(conn, key)?,
        open_job,
        tombstone,
    })
}

/// Moves each staged file to its path under `generation_dir`, and syncs every directory a move
/// wrote before a commit names the files.
fn publish(moves: &[(PathBuf, PathBuf)], generation_dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(generation_dir)?;
    let mut written: BTreeSet<PathBuf> = generation_dir
        .ancestors()
        .take(4)
        .map(Path::to_path_buf)
        .collect();
    for (staged, target) in moves {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
            written.extend(
                parent
                    .ancestors()
                    .take_while(|dir| dir.starts_with(generation_dir))
                    .map(Path::to_path_buf),
            );
        }
        std::fs::rename(staged, target)?;
    }
    for dir in &written {
        crate::retrieval::fetch::sync_dir(dir)?;
    }
    Ok(())
}

/// Whether `path` holds exactly `file`'s bytes.
fn holds(path: &Path, file: &SortieFile) -> io::Result<bool> {
    if crate::retrieval::fetch::file_len(path) != Some(file.bytes) {
        return Ok(false);
    }
    Ok(crate::retrieval::fetch::sha256_of(&mut std::fs::File::open(path)?)? == file.sha256)
}

/// What every file the index names holds on disk now.
fn rehash(files: &[SortieFile], generation_dir: &Path) -> io::Result<ArchiveState> {
    let mut state = ArchiveState::Ok;
    for file in files {
        let path = generation_dir.join(&file.path);
        if crate::retrieval::fetch::file_len(&path).is_none() {
            return Ok(ArchiveState::FilesMissing);
        }
        if !holds(&path, file)? {
            state = ArchiveState::HashMismatch;
        }
    }
    Ok(state)
}

/// The index row an imported sortie gets: the flight's facts from its `sortie.json`, `holding`
/// all only when nothing was left out anywhere, and every file verified.
fn imported_row(key: &SortieKey, generation: NonZeroU64, sortie: &SortieJson) -> IndexedSortie {
    let whole = sortie.omitted.is_empty() && sortie.holding_at_source == archive::Holding::All;
    IndexedSortie {
        row: index::SortieIndexRow {
            key: key.clone(),
            generation,
            origin: record_origin(sortie.origin),
            sysid: sortie.source_sysid.and_then(Sysid::new),
            armed_at_ms: sortie.armed_at_ms,
            disarmed_at_ms: sortie.disarmed_at_ms,
            end: index_end(sortie.end_reason),
            holding: if whole { Holding::All } else { Holding::Some },
            archive: ArchiveState::Ok,
        },
        files: sortie
            .files
            .iter()
            .map(|file| SortieFile {
                path: file.path.clone(),
                role: file.role.clone(),
                sha256: file.sha256.clone(),
                bytes: file.bytes,
            })
            .collect(),
    }
}

fn import_audit(
    tx: &Transaction<'_>,
    actor: &Actor,
    verified: &VerifiedSummary,
    key: &SortieKey,
    generation: NonZeroU64,
    sysid: Option<Sysid>,
    outcome: &str,
) -> Result<(), StoreError> {
    let (device, sortie) = (key.device.as_str(), key.sortie.as_str());
    let mut params = serde_json::json!({
        "device_id": device,
        "sortie_id": sortie,
        "generation": generation.get(),
        "outcome": outcome,
        "signer": {"fingerprint": verified.fingerprint, "trust": verified.trust},
        "archive_sha256": verified.archive_sha256,
    });
    let target = match sysid {
        Some(sysid) => {
            params["sysid"] = serde_json::json!(sysid.get());
            format!("vehicle:{}", sysid.get())
        }
        None => format!("sortie:{device}/{sortie}"),
    };
    record_audit(tx, actor, IMPORT, &target, &params).map_err(StoreError::from)
}

/// The parts of a verified import a commit transaction writes.
#[derive(Clone)]
struct VerifiedSummary {
    archive_sha256: String,
    fingerprint: String,
    trust: SignerTrust,
}

impl SignerTrust {
    fn as_str(self) -> &'static str {
        match self {
            SignerTrust::Own => "own",
            SignerTrust::Accepted => "accepted",
        }
    }
}

/// How a commit transaction ended.
enum Committed {
    /// Written. The generations the index or an open job names now.
    Written(Vec<NonZeroU64>),
    /// The index no longer held what the decision read. Nothing was written.
    Changed,
}

impl SortieArchives {
    async fn import(
        &self,
        actor: Actor,
        query: ImportQuery,
        headers: &HeaderMap,
        body: Body,
    ) -> Result<SortieImport, RecordsError> {
        if query.accept_signer.is_some() && !is_admin(&actor) {
            return Err(RecordsError::AdminRequired);
        }
        let length = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(RecordsError::LengthRequired)?;
        if length > MAX_UPLOAD_BYTES {
            return Err(RecordsError::ArchiveTooLarge {
                max: MAX_UPLOAD_BYTES,
            });
        }
        let _running = self
            .inner
            .importing
            .try_lock()
            .map_err(|_| RecordsError::ArchiveImportRunning)?;
        let staging = self.parts().staging.clone();
        clear(&staging).await;
        let imported = self.import_running(actor, query, length, body).await;
        clear(&staging).await;
        imported
    }

    async fn import_running(
        &self,
        actor: Actor,
        query: ImportQuery,
        length: u64,
        body: Body,
    ) -> Result<SortieImport, RecordsError> {
        let parts = self.parts();
        let staging = parts.staging.clone();
        let room = |needed: u64| -> Result<(), RecordsError> {
            match self.free_space(&staging) {
                Some(free) if free < needed => {
                    Err(RecordsError::StorageInsufficient { needed, free })
                }
                _ => Ok(()),
            }
        };
        let floor = |bytes: u64| bytes.saturating_add(STORAGE_FLOOR_BYTES);
        room(floor(length))?;
        let upload = staging.join(UPLOAD_FILE);
        let archive_sha256 = self
            .receive(body, &upload, length)
            .await
            .map_err(|error| self.write_failure(&error, floor(length)))?;
        if let Some(hooks) = &parts.hooks {
            hooks.after_upload().await;
        }
        let opened_at = upload.clone();
        let verified = tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(&opened_at).map_err(|_| RecordsError::Storage)?;
            archive::open(io::BufReader::new(file)).map_err(archive_error)
        })
        .await
        .map_err(|_| RecordsError::Storage)??;

        let fingerprint = verified.signer_fingerprint.to_string();
        let own = hex(&Sha256::digest(parts.signer.certificate_der()));
        let trust = if fingerprint == own {
            SignerTrust::Own
        } else if query.accept_signer.as_deref() == Some(fingerprint.as_str()) {
            SignerTrust::Accepted
        } else {
            return Err(RecordsError::ArchiveSignerUnknown {
                signer_fingerprint: fingerprint,
                claimed_gcs_id: verified.manifest.exporter.gcs_id.clone(),
            });
        };
        let entry_bytes = verified
            .manifest
            .entries
            .iter()
            .map(|entry| entry.bytes)
            .fold(0, u64::saturating_add);
        room(floor(entry_bytes))?;

        let entries_dir = staging.join(ENTRIES_DIR);
        let hooks = parts.hooks.clone();
        let extracted_to = entries_dir.clone();
        let offered = tokio::task::spawn_blocking(move || {
            extract_all(verified, &extracted_to, hooks.as_deref())
        })
        .await
        .map_err(|_| RecordsError::Storage)?
        .map_err(|failure| match failure {
            Extract::Archive(error) => archive_error(error),
            Extract::Write(kind) => self.write_failure(&io::Error::from(kind), floor(entry_bytes)),
        })?;

        let verified = Verified {
            archive_sha256,
            signer: ImportSigner { fingerprint, trust },
            sorties: offered,
            entries_dir,
        };
        let mut results = Vec::with_capacity(verified.sorties.len());
        let mut changed = false;
        for offered in &verified.sorties {
            let result = self
                .commit_sortie(&actor, &verified, offered, query.include_deleted)
                .await?;
            changed |= matches!(
                result.outcome,
                ImportOutcome::Indexed | ImportOutcome::Replaced | ImportOutcome::Repaired
            );
            results.push(result);
        }
        if changed {
            (parts.retrievals.parts().on_indexed)();
        }
        Ok(SortieImport {
            archive_sha256: verified.archive_sha256,
            signer: verified.signer,
            results,
        })
    }

    /// A write to staging that failed: out of space answers how much the import needs.
    fn write_failure(&self, error: &io::Error, needed: u64) -> RecordsError {
        if is_out_of_space(error.kind()) {
            return RecordsError::StorageInsufficient {
                needed,
                free: self.free_space(&self.parts().staging).unwrap_or(0),
            };
        }
        match error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<UploadFailure>())
        {
            Some(UploadFailure::Timeout) => RecordsError::UploadTimeout,
            Some(UploadFailure::Incomplete) => RecordsError::UploadIncomplete,
            None => {
                tracing::error!(%error, "sortie import not staged");
                RecordsError::Storage
            }
        }
    }

    /// Streams the body to `path`, hashing it, and drops an upload that sends nothing for
    /// `upload_idle` or runs past `upload_total`. Returns the upload's sha256.
    async fn receive(&self, mut body: Body, path: &Path, length: u64) -> io::Result<String> {
        let limits = self.parts().limits;
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let mut file = tokio::fs::File::create(path).await?;
        let failure = |failure: UploadFailure| io::Error::other(failure);
        let transfer = async {
            let mut hasher = Sha256::new();
            let mut received = 0u64;
            loop {
                let frame = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx));
                let frame = tokio::time::timeout(limits.upload_idle, frame)
                    .await
                    .map_err(|_| failure(UploadFailure::Timeout))?;
                let Some(frame) = frame else {
                    break;
                };
                let frame = frame.map_err(|_| failure(UploadFailure::Incomplete))?;
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                received += data.len() as u64;
                if received > length {
                    return Err(failure(UploadFailure::Incomplete));
                }
                hasher.update(&data);
                file.write_all(&data).await?;
            }
            if received != length {
                return Err(failure(UploadFailure::Incomplete));
            }
            file.sync_all().await?;
            Ok(hex(&hasher.finalize()))
        };
        tokio::time::timeout(limits.upload_total, transfer)
            .await
            .map_err(|_| failure(UploadFailure::Timeout))?
    }

    /// Decides and commits one sortie under its slot, and answers its outcome.
    async fn commit_sortie(
        &self,
        actor: &Actor,
        verified: &Verified,
        offered: &Offered,
        include_deleted: bool,
    ) -> Result<SortieImportResult, RecordsError> {
        let sortie = &offered.sortie;
        let answer = |outcome, files_not_added, refusal| SortieImportResult {
            device_id: sortie.device_id.clone(),
            sortie_id: sortie.sortie_id.clone(),
            generation: sortie.generation,
            outcome,
            files_not_added,
            refusal,
        };
        let refuse = |code: &str, params| {
            answer(
                ImportOutcome::Refused,
                0,
                Some(ImportRefusal {
                    code: code.to_owned(),
                    params,
                }),
            )
        };
        let (Some(device), Some(sortie_id), Some(generation)) = (
            DeviceId::parse(&sortie.device_id),
            SortieId::parse(&sortie.sortie_id),
            NonZeroU64::new(sortie.generation),
        ) else {
            return Err(RecordsError::ArchiveInvalid {
                reason: archive::InvalidReason::SortieKey.as_str(),
            });
        };
        let key = SortieKey {
            device,
            sortie: sortie_id,
        };
        let retrievals = &self.parts().retrievals;
        let guard = match retrievals.reserve(&key, SlotHolder::Import) {
            Ok(guard) => guard,
            Err(Refused::Closed) => return Err(RecordsError::Storage),
            Err(refused) => {
                let code = RecordsError::from(refused).code();
                return Ok(refuse(code, serde_json::json!({})));
            }
        };
        let store = &retrievals.parts().store;
        let read_key = key.clone();
        let standing = store.read(move |conn| standing(conn, &read_key)).await?;
        if standing.open_job {
            return Ok(refuse(
                RecordsError::RetrievalInProgress.code(),
                serde_json::json!({}),
            ));
        }
        let summary = VerifiedSummary {
            archive_sha256: verified.archive_sha256.clone(),
            fingerprint: verified.signer.fingerprint.clone(),
            trust: verified.signer.trust,
        };
        let decision = decide(
            standing.held.as_ref(),
            standing.tombstone,
            sortie,
            include_deleted,
        );
        let result = match decision {
            Decision::Refuse(refusal) => answer(ImportOutcome::Refused, 0, Some(refusal)),
            Decision::Unchanged { files_not_added } => {
                answer(ImportOutcome::Unchanged, files_not_added, None)
            }
            Decision::Publish { replacing } => {
                self.publish_sortie(
                    actor,
                    verified,
                    offered,
                    &key,
                    generation,
                    replacing,
                    &summary,
                    include_deleted,
                )
                .await?;
                let outcome = if replacing.is_some() {
                    ImportOutcome::Replaced
                } else {
                    ImportOutcome::Indexed
                };
                answer(outcome, 0, None)
            }
            Decision::Repair { files_not_added } => {
                let Some(held) = standing.held else {
                    return Err(RecordsError::Storage);
                };
                self.repair_sortie(actor, verified, sortie, held, &summary)
                    .await?;
                answer(ImportOutcome::Repaired, files_not_added, None)
            }
        };
        drop(guard);
        Ok(result)
    }

    /// Moves the archive's files into its generation's directory, then indexes them with the
    /// sortie's context and audit row in one transaction. A replaced generation's directory goes
    /// after the commit, unless the index or an open job still names it.
    #[allow(clippy::too_many_arguments)]
    async fn publish_sortie(
        &self,
        actor: &Actor,
        verified: &Verified,
        offered: &Offered,
        key: &SortieKey,
        generation: NonZeroU64,
        replacing: Option<NonZeroU64>,
        summary: &VerifiedSummary,
        include_deleted: bool,
    ) -> Result<(), RecordsError> {
        let sortie = &offered.sortie;
        let archive = self.parts().retrievals.parts().archive.clone();
        let generation_dir = archive.generation_dir(key, generation);
        let moves: Vec<(PathBuf, PathBuf)> = sortie
            .files
            .iter()
            .map(|file| {
                (
                    verified
                        .entries_dir
                        .join(staged_name(&sortie.file_entry(&file.path))),
                    generation_dir.join(&file.path),
                )
            })
            .collect();
        let published_dir = generation_dir.clone();
        blocking(move || publish(&moves, &published_dir))
            .await
            .map_err(|error| self.write_failure(&error, 0))?;
        if let Some(hooks) = &self.parts().hooks {
            hooks.before_import_commit(key).await;
        }
        let indexed = imported_row(key, generation, sortie);
        let sysid = indexed.row.sysid;
        let (commit_key, summary, actor) = (key.clone(), summary.clone(), actor.clone());
        let texts = (
            offered.sortie_text.clone(),
            offered.gcs_events.clone(),
            offered.cameras.clone(),
            offered.flown_plan.clone(),
            offered.captures.clone().unzip(),
        );
        let outcome = if replacing.is_some() {
            "replaced"
        } else {
            "indexed"
        };
        let committed =
            self.parts()
                .retrievals
                .parts()
                .store
                .write(Durability::Critical, move |tx| {
                    let held = index::get(tx, &commit_key)?.map(|held| held.row.generation);
                    if held != replacing {
                        return Ok(Committed::Changed);
                    }
                    if held.is_none()
                        && !include_deleted
                        && standing(tx, &commit_key)?.tombstone.is_some()
                    {
                        return Ok(Committed::Changed);
                    }
                    let now = now_ms();
                    index::put(tx, &indexed, now).map_err(|error| match error {
                        index::PutError::Store(error) => error,
                        index::PutError::InvalidFile(path) => StoreError::from(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("sortie file {path:?} is not archivable"),
                        )),
                    })?;
                    tx.execute(
                        "INSERT OR REPLACE INTO sortie_context (device_id, sortie_id, generation,
                         signer_fingerprint, trust, archive_sha256, sortie_json, gcs_events,
                         cameras, flown_plan, imported_at_ms, captures, calibrations)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                        params![
                            commit_key.device.as_str(),
                            commit_key.sortie.as_str(),
                            index::generation_column(generation)?,
                            summary.fingerprint,
                            summary.trust.as_str(),
                            summary.archive_sha256,
                            texts.0,
                            texts.1,
                            texts.2,
                            texts.3,
                            now,
                            texts.4.0,
                            texts.4.1,
                        ],
                    )?;
                    import_audit(
                        tx,
                        &actor,
                        &summary,
                        &commit_key,
                        generation,
                        sysid,
                        outcome,
                    )?;
                    Ok::<_, StoreError>(Committed::Written(
                        crate::retrieval::directory_generations(tx, &commit_key)?,
                    ))
                })
                .await;
        let kept = match committed {
            Ok(Committed::Written(kept)) => kept,
            other => {
                let unnamed = generation_dir.clone();
                let _ = blocking(move || {
                    remove_dir_if_present(&unnamed);
                    Ok(())
                })
                .await;
                return Err(match other {
                    Err(error) => error.into(),
                    _ => {
                        tracing::error!(sortie = %key.sortie, "the index changed under an import's slot");
                        RecordsError::Storage
                    }
                });
            }
        };
        if let Some(old) = replacing.filter(|old| !kept.contains(old)) {
            let old_dir = archive.generation_dir(key, old);
            let _ = blocking(move || {
                remove_dir_if_present(&old_dir);
                Ok(())
            })
            .await;
        }
        Ok(())
    }

    /// Puts the archive's bytes back at each index-named path that lost them, rehashes every
    /// file the index names, and writes the state that finds with the audit row. `ok` only when
    /// every file verifies.
    async fn repair_sortie(
        &self,
        actor: &Actor,
        verified: &Verified,
        sortie: &SortieJson,
        held: IndexedSortie,
        summary: &VerifiedSummary,
    ) -> Result<(), RecordsError> {
        let key = held.row.key.clone();
        let generation = held.row.generation;
        let generation_dir = self
            .parts()
            .retrievals
            .parts()
            .archive
            .generation_dir(&key, generation);
        let offered: HashSet<&str> = sortie.files.iter().map(|file| file.path.as_str()).collect();
        let candidates: Vec<(SortieFile, PathBuf)> = held
            .files
            .iter()
            .filter(|file| offered.contains(file.path.as_str()))
            .map(|file| {
                let staged = verified
                    .entries_dir
                    .join(staged_name(&sortie.file_entry(&file.path)));
                (file.clone(), staged)
            })
            .collect();
        let dir = generation_dir.clone();
        blocking(move || {
            let mut moves = Vec::new();
            for (file, staged) in candidates {
                let target = dir.join(&file.path);
                if !holds(&target, &file)? {
                    moves.push((staged, target));
                }
            }
            publish(&moves, &dir)
        })
        .await
        .map_err(|error| self.write_failure(&error, 0))?;
        if let Some(hooks) = &self.parts().hooks {
            hooks.before_import_commit(&key).await;
        }
        let files = held.files.clone();
        let dir = generation_dir.clone();
        let state = blocking(move || rehash(&files, &dir))
            .await
            .map_err(|_| RecordsError::Storage)?;
        let (summary, actor) = (summary.clone(), actor.clone());
        let committed = self
            .parts()
            .retrievals
            .parts()
            .store
            .write(Durability::Critical, move |tx| {
                if index::get(tx, &key)?.as_ref() != Some(&held) {
                    return Ok(Committed::Changed);
                }
                index::mark_archive(tx, &key, generation, state)?;
                import_audit(
                    tx,
                    &actor,
                    &summary,
                    &key,
                    generation,
                    held.row.sysid,
                    "repaired",
                )?;
                Ok::<_, StoreError>(Committed::Written(Vec::new()))
            })
            .await?;
        match committed {
            Committed::Written(_) => Ok(()),
            Committed::Changed => {
                tracing::error!("the index changed under an import's slot");
                Err(RecordsError::Storage)
            }
        }
    }
}

/// Why an upload stopped short.
#[derive(Debug, Clone, Copy)]
enum UploadFailure {
    Timeout,
    Incomplete,
}

impl std::fmt::Display for UploadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            UploadFailure::Timeout => "upload_timeout",
            UploadFailure::Incomplete => "upload_incomplete",
        })
    }
}

impl std::error::Error for UploadFailure {}

/// Why extracting a verified archive to staging stopped.
enum Extract {
    Archive(ArchiveError),
    Write(io::ErrorKind),
}

/// Writes every entry to `entries_dir` under its flat name, verifying each against the manifest,
/// and reads each sortie's context files back as text that parses as its type.
fn extract_all<R: Read + io::Seek>(
    mut verified: VerifiedArchive<R>,
    entries_dir: &Path,
    hooks: Option<&dyn ArchiveHooks>,
) -> Result<Vec<Offered>, Extract> {
    let write = |error: io::Error| Extract::Write(error.kind());
    std::fs::create_dir_all(entries_dir).map_err(write)?;
    let names: Vec<String> = verified
        .manifest
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect();
    for name in &names {
        if let Some(hooks) = hooks {
            hooks.staging_write(name).map_err(write)?;
        }
        let path = entries_dir.join(staged_name(name));
        let mut file = std::fs::File::create(&path).map_err(write)?;
        verified
            .extract(name, &mut file)
            .map_err(|error| match error {
                ArchiveError::Output { kind } => Extract::Write(kind),
                other => Extract::Archive(other),
            })?;
        file.sync_all().map_err(write)?;
    }
    let read = |name: &str| std::fs::read(entries_dir.join(staged_name(name))).map_err(write);
    let context = || {
        Extract::Archive(ArchiveError::Invalid {
            reason: archive::InvalidReason::Listing,
        })
    };
    let mut offered = Vec::with_capacity(verified.sorties.len());
    for sortie in verified.sorties {
        let prefix = sortie.prefix();
        let text = |name: &str, included: bool| -> Result<Option<String>, Extract> {
            if !included {
                return Ok(None);
            }
            String::from_utf8(read(&format!("{prefix}{name}"))?)
                .map(Some)
                .map_err(|_| context())
        };
        let included = |part: ContextPart| part.status == ContextStatus::Included;
        let gcs_events = text(archive::GCS_EVENTS, included(sortie.context.gcs_events))?;
        let cameras = text(archive::CAMERAS, included(sortie.context.cameras))?;
        let flown_plan = text(archive::FLOWN_PLAN, included(sortie.context.flown_plan))?;
        let parses = gcs_events
            .as_deref()
            .is_none_or(|text| parse_events(text).is_some())
            && cameras
                .as_deref()
                .is_none_or(|text| serde_json::from_str::<CamerasJson>(text).is_ok())
            && flown_plan
                .as_deref()
                .is_none_or(|text| serde_json::from_str::<FlownPlan>(text).is_ok());
        if !parses {
            return Err(context());
        }
        let captures = if sortie.context.captures.status == ContextStatus::Included {
            let jsonl = text(archive::CAPTURES, true)?.unwrap_or_default();
            let mut calibrations = Vec::new();
            for name in &sortie.context.captures.calibrations {
                let entry = sortie.calibration_entry(name);
                let file = String::from_utf8(read(&entry)?).map_err(|_| context())?;
                calibrations.push(file);
            }
            let kept = offered_captures(&sortie, &jsonl, &calibrations).ok_or_else(context)?;
            Some((jsonl, kept))
        } else {
            None
        };
        let sortie_text = text(archive::SORTIE_JSON, true)?.unwrap_or_default();
        offered.push(Offered {
            sortie,
            sortie_text,
            gcs_events,
            cameras,
            flown_plan,
            captures,
        });
    }
    Ok(offered)
}

/// Checks an offered sortie's capture records and calibration files, and returns the
/// calibrations as the one JSON array `sortie_context` keeps. Every line parses, names this
/// sortie and a photo it lists in `files` or `omitted`, `seq` rises, a camera names a listed
/// calibration, and each calibration file is the one its name says.
fn offered_captures(sortie: &SortieJson, jsonl: &str, calibrations: &[String]) -> Option<String> {
    let names = &sortie.context.captures.calibrations;
    let files: HashSet<&str> = sortie
        .files
        .iter()
        .chain(&sortie.omitted)
        .map(|file| file.path.as_str())
        .collect();
    let lines_fit = jsonl.is_empty()
        || jsonl.ends_with('\n')
            && jsonl
                .split_terminator('\n')
                .all(|line| (line.len() as u64) < archive::MAX_CAPTURE_LINE_BYTES);
    if !lines_fit {
        return None;
    }
    let records = parse_captures(jsonl)?;
    let mut last_seq = None;
    for record in &records {
        let ours = record.sortie.device_id == sortie.device_id
            && record.sortie.sortie_id == sortie.sortie_id
            && record.sortie.generation == sortie.generation;
        let rising = last_seq.is_none_or(|last| record.seq > last);
        let camera = record.camera.as_ref().is_none_or(|camera| {
            camera.calibration == archive::calibration_name(&camera.part_id, camera.revision)
                && names.contains(&camera.calibration)
        });
        if !ours || !rising || !camera || !files.contains(record.image.name.as_str()) {
            return None;
        }
        last_seq = Some(record.seq);
    }
    let mut parsed = Vec::with_capacity(calibrations.len());
    for (name, text) in names.iter().zip(calibrations) {
        let file: CalibrationFile = serde_json::from_str(text).ok()?;
        let named =
            file.name == *name && archive::calibration_name(&file.part_id, file.revision) == *name;
        if !named {
            return None;
        }
        parsed.push(file);
    }
    serde_json::to_string(&parsed).ok()
}

async fn clear(staging: &Path) {
    let staging = staging.to_owned();
    let _ = blocking(move || {
        remove_dir_if_present(&staging);
        Ok(())
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{ArchiveState, EndReason, Holding, SortieIndexRow};

    /// A port that never answers the flown plan, as one stuck on a locked database.
    struct Stuck;

    impl ContextPort for Stuck {
        fn cameras(&self, _: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>> {
            Box::pin(async { None })
        }

        fn flown_plan(&self, _: Sysid, _: i64, _: i64) -> BoxFuture<'_, FlownPlanAnswer> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_port_that_does_not_answer_leaves_the_plan_unavailable() {
        let row = SortieIndexRow {
            key: SortieKey {
                device: DeviceId::parse("dx-000000000000000A").unwrap(),
                sortie: SortieId::parse("1-20261208T100000Z").unwrap(),
            },
            generation: NonZeroU64::MIN,
            origin: crate::RecordOrigin::Real,
            sysid: Sysid::new(1),
            armed_at_ms: Some(1),
            disarmed_at_ms: Some(2),
            end: EndReason::Disarm,
            holding: Holding::All,
            archive: ArchiveState::Ok,
        };
        assert_eq!(
            own_flown_upload(&Stuck, &row).await,
            FlownUpload {
                plan: FlownPlanAnswer::Unavailable,
                upload_id: None,
            }
        );
    }
}
