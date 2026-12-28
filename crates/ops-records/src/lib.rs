//! The GCS event recorder, the vehicle message log (spec OPS-04, REC-25), and the sortie index with
//! its derived cache (REC-16, REC-24), and sortie retrieval from the vehicles (REC-17, REC-18).
//!
//! A [`Recorder`] takes events and STATUSTEXT chunks without ever blocking the sender, joins the
//! chunks into lines, and writes both to the store in batches. Whatever it could not keep, because
//! a sender fell behind or its queue was full, becomes an event of its own.

pub mod archive_io;
pub mod auto;
pub mod cache;
pub mod capture_join;
pub mod check;
pub mod clearance;
pub mod delete;
mod events;
pub mod field_analysis;
pub mod files;
pub mod in_flight;
pub mod index;
pub mod inefficiency;
pub mod judgment;
mod lineage;
pub mod listing;
mod message_log;
pub mod patrol_runs;
pub mod query;
pub mod release;
pub mod retrieval;
mod review;
pub mod series;
pub mod tracks;
pub mod yield_port;

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use simi_http::EventKind as AuditKind;
use simi_http::{ApiError, AssistantClass, Audit, Auth, DomainError, Role, RouteSpec, Routes};
use simi_store::{Store, StoreError, rusqlite};

pub use events::{
    EventKind, EventKindName, EventPage, GcsEvent, RecordOrigin, RecordedEvent, Recorder,
};
pub use listing::Sorties;
pub use message_log::{MessagePage, Severity, StatusText, VehicleMessage};
pub use retrieval::Retrievals;
pub use review::{
    ChannelAnswer, FlownPlanCard, InefficiencyAnswer, InefficientSegment, PlanFirmware, PlanItem,
    PlanProgress, PlanRevision, SortieFacts, SortieGcsEvent, SortieGcsEvents,
};

pub const MIGRATIONS: simi_store::MigrationSet = simi_store::migrations!(
    "ops_records",
    [
        "0001_gcs_events",
        "0002_message_log",
        "0003_event_origin",
        "0004_sortie_index",
        "0005_retrieval_jobs",
        "0006_auto_release",
        "0007_retrieval_job_ids",
        "0008_sortie_deletions",
        "0009_sortie_context",
        "0010_sortie_context_captures",
        "0011_field_analyses",
        "0012_retrieval_paused"
    ]
);

/// `GET /vehicles/{sysid}/messages` and `GET /events`, to nest under `/api/ops/v1`.
pub fn routes(store: Store) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(message_log::list_messages), read)
        .route(simi_http::handler!(events::list_events), read)
        .with_state(store)
}

/// `GET /vehicles/{sysid}/sorties`, to nest under `/api/ops/v1`.
pub fn sortie_routes(sorties: Sorties) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(listing::vehicle_sorties),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(sorties)
}

/// `GET /sorties`, `/sorties/calendar`, `/sorties/tracks` and `/sorties/{device_id}/{sortie_id}`,
/// to nest under `/api/ops/v1`. They read the index in `gcs.db` and the derived cache only.
pub fn query_routes(index: Store, cache: cache::SortieCache) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(query::list_sorties), read)
        .route(simi_http::handler!(query::sortie_calendar), read)
        .route(simi_http::handler!(query::sortie_tracks), read)
        .route(simi_http::handler!(query::sortie_view), read)
        .with_state(query::Queries::new(index, cache))
}

/// `GET /sorties/{device_id}/{sortie_id}/flown-plan`, `/channels/{name}`, `/terrain-clearance` and
/// `/inefficiency`, to nest under `/api/ops/v1`. They read the index and the derived cache; the
/// flown plan also asks `context`, and the clearance reads `terrain`.
pub fn review_routes(
    index: Store,
    cache: cache::SortieCache,
    context: std::sync::Arc<dyn archive_io::ContextPort>,
    terrain: std::sync::Arc<dyn clearance::SortieTerrain>,
) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(review::flown_plan), read)
        .route(simi_http::handler!(review::sortie_channel), read)
        .route(simi_http::handler!(review::terrain_clearance), read)
        .route(simi_http::handler!(review::sortie_inefficiency), read)
        .with_state(review::Review {
            index,
            cache,
            context,
            terrain,
        })
}

/// `GET /sorties/{device_id}/{sortie_id}/judgment` and `POST /sorties/judgments`, to nest under
/// `/api/ops/v1`. The group judgment computes and writes no record, and a POST may not be an
/// assistant read.
pub fn judgment_routes(judgments: judgment::service::Judgments) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(judgment::http::sortie_judgment),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(judgment::http::group_judgment),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("computes, writes no record"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(judgments)
}

/// `GET /patrols/{route_key}/runs`, `/runs/{device_id}/{sortie_id}` and `/compare`, to nest under
/// `/api/ops/v1`. They read the index, the derived cache and the archive, and ask `context` for
/// each candidate's plan card and `uploads` for the route's upload records. Nothing is written.
pub fn patrol_routes(
    index: Store,
    cache: cache::SortieCache,
    archive: index::Archive,
    context: std::sync::Arc<dyn archive_io::ContextPort>,
    uploads: std::sync::Arc<dyn patrol_runs::PatrolUploads>,
) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(patrol_runs::patrol_runs), read)
        .route(simi_http::handler!(patrol_runs::patrol_run), read)
        .route(simi_http::handler!(patrol_runs::patrol_compare), read)
        .with_state(patrol_runs::PatrolRuns {
            index,
            cache,
            archive,
            context,
            uploads,
        })
}

/// The retrieval routes: start, list, cancel, pause, and the archive's usage, to nest under
/// `/api/ops/v1`. Operators may retrieve; it only copies to the GCS (spec REC-17).
pub fn retrieval_routes(retrievals: Retrievals) -> Routes {
    let write = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("audited in the transaction that writes the job, with the sysid"),
        assistant: AssistantClass::Forbidden,
    };
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(retrieval::start_retrieval), write)
        .route(simi_http::handler!(retrieval::list_retrievals), read)
        .route(simi_http::handler!(retrieval::cancel_retrieval), write)
        .route(simi_http::handler!(retrieval::pause_retrieval), write)
        .route(simi_http::handler!(retrieval::archive_usage), read)
        .with_state(retrievals)
}

/// `POST` and `GET /sorties/{device_id}/{sortie_id}/field-analysis`, to nest under
/// `/api/ops/v1`. Operators may start one; it only reads the archive and proposes a reshoot.
pub fn field_analysis_routes(analyses: field_analysis::FieldAnalyses) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(field_analysis::start_field_analysis),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited(
                    "audited in the transaction that writes the analysis, with the sysids",
                ),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(field_analysis::field_analysis),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(analyses)
}

/// `GET /vehicles/{sysid}/in-flight-analysis`, to nest under `/api/ops/v1`.
pub fn in_flight_routes(analyses: in_flight::InFlightAnalyses) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(in_flight::in_flight_analysis),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(analyses)
}

/// `POST /sorties/{device_id}/{sortie_id}/release`, to nest under `/api/ops/v1`. Admins only: it
/// deletes the vehicle's copy.
pub fn release_routes(retrievals: Retrievals) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(release::release_sortie),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("audited in the intent transaction, with the sysid"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(retrievals)
}

/// `DELETE /sorties/{device_id}/{sortie_id}`, `POST /sorties/delete` and
/// `GET /sorties/deletion-candidates`, to nest under `/api/ops/v1`. Admins only: a deletion is
/// irreversible, and the candidates feed one.
pub fn deletion_routes(deletions: delete::Deletions) -> Routes {
    let write = RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::NotAudited("audited in the delete transaction, with the sysid"),
        assistant: AssistantClass::Forbidden,
    };
    let read = RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(delete::delete_sortie), write)
        .route(simi_http::handler!(delete::delete_sorties), write)
        .route(simi_http::handler!(delete::deletion_candidates), read)
        .with_state(deletions)
}

/// `POST /sorties/export` and `POST /sorties/import`, to nest under `/api/ops/v1`. Operators may;
/// accepting a foreign signer on import is for admins.
pub fn archive_routes(archives: archive_io::SortieArchives) -> Routes {
    let transfer = |audit| RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited(audit),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(
            simi_http::handler!(archive_io::export_sorties),
            transfer("audited when the stream starts and ends, with the sysids"),
        )
        .route(
            simi_http::handler!(archive_io::import_sorties),
            transfer("audited in each sortie's commit transaction, with the sysid"),
        )
        .with_state(archives)
}

/// The archive check and orphan removal routes, to nest under `/api/ops/v1`. Operators read the
/// results; admins start, cancel and remove.
pub fn archive_check_routes(checks: check::ArchiveChecks) -> Routes {
    let admin = |audit| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit,
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(
            simi_http::handler!(check::start_check),
            admin(Audit::Audited(AuditKind::setting("records.archive_check"))),
        )
        .route(
            simi_http::handler!(check::latest_check),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(check::cancel_check),
            admin(Audit::Audited(AuditKind::setting(
                "records.archive_check_cancel",
            ))),
        )
        .route(
            simi_http::handler!(check::remove_orphans),
            admin(Audit::NotAudited(
                "audited before removal with the paths, and after with the outcomes",
            )),
        )
        .with_state(checks)
}

/// `POST /archive/cache/rebuild` and `GET /archive/cache`, to nest under `/api/ops/v1`.
pub fn cache_routes(filler: cache::FillerHandle) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(cache::rebuild_cache),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(AuditKind::setting("records.cache_rebuild")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(cache::cache_fill),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(filler)
}

/// `GET /lineage/{kind}/{id}`, to nest under `/api/ops/v1`. `store` must have
/// `simi_store::lineage::MIGRATIONS` applied; `context` answers an own sortie's flown plan.
pub fn lineage_routes(
    store: Store,
    context: std::sync::Arc<dyn archive_io::ContextPort>,
) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(lineage::get_lineage),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(lineage::Lineage { store, context })
}

/// `POST /sorties/{device_id}/{sortie_id}/files/{name}/ticket` and `GET /files/{ticket}`, to nest
/// under `/api/ops/v1`. An operator asks for a ticket; the ticket alone opens its one file.
pub fn file_routes(files: files::Files) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(files::issue_ticket),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a read ticket for one held file"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(files::serve_file),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited("the ticket is the authority; read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(files)
}

/// `POST /vehicles/{sysid}/flight-log/yield`, to nest under `/api/ops/v1`.
pub fn yield_routes(port: std::sync::Arc<dyn yield_port::FlightLogYieldPort>) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(yield_port::flight_log_yield),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::Audited(AuditKind::flight_command("records.flight_log_yield")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(port)
}

/// What a release found wrong with the archive copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyProblem {
    ArchiveState,
    Missing,
    Size,
    Hash,
    Unsyncable,
}

impl VerifyProblem {
    fn as_str(self) -> &'static str {
        match self {
            VerifyProblem::ArchiveState => "archive_state",
            VerifyProblem::Missing => "missing",
            VerifyProblem::Size => "size",
            VerifyProblem::Hash => "hash",
            VerifyProblem::Unsyncable => "unsyncable",
        }
    }
}

/// Why a companion's yield answer was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YieldFailure {
    Invalid,
    Status,
    ResponseForged,
}

impl YieldFailure {
    fn as_str(self) -> &'static str {
        match self {
            YieldFailure::Invalid => "invalid",
            YieldFailure::Status => "status",
            YieldFailure::ResponseForged => "response_forged",
        }
    }
}

#[derive(Debug)]
pub enum RecordsError {
    /// The sysid is outside 1..=250.
    UnknownVehicle,
    /// No companion is paired for the sysid, so it holds no sorties this GCS can list.
    DeviceNotPaired,
    /// Appendix B `FlightLogRetrieval`: the vehicle is armed, or its armed state is not known.
    VehicleArmed {
        reason: ops_api::BlockReason,
    },
    CompanionUnreachable,
    /// The companion answered, but not with a listing this GCS can use.
    CompanionListingFailed,
    SortieNotOnVehicle,
    UnknownSortieFile,
    NoFilesChosen,
    RetrievalInProgress,
    /// The vehicle lists an older generation than the archive holds. Retrieving it would replace
    /// the newer files with older ones, which may be their only copy.
    GenerationRegressed {
        held: u64,
        offered: u64,
    },
    StorageInsufficient {
        needed: u64,
        free: u64,
    },
    UnknownRetrieval,
    RetrievalFinished,
    InvalidQuery,
    Storage,
    /// The archive holds no sortie under the key, or the key does not parse.
    SortieNotHeld,
    ReleaseInProgress,
    ReleaseGenerationStale {
        held: u64,
        requested: u64,
    },
    SortiePartiallyDownloaded,
    SortieNotVerified {
        path: Option<String>,
        problem: VerifyProblem,
    },
    ReleaseRefusedNewerGeneration {
        held: u64,
        vehicle: u64,
    },
    SortieLogPending,
    /// The index row changed between the hash and the release intent.
    SortieChanged,
    SortieReleasedElsewhere {
        vehicle_generation: Option<u64>,
    },
    ReleaseUnknown {
        release_id: i64,
        reason: release::SortieReleaseReason,
    },
    ReleaseNotApplied {
        release_id: i64,
    },
    CompanionYieldUnsupported,
    CompanionYieldFailed {
        reason: YieldFailure,
    },
    /// `keys` is empty or absent.
    SortieKeysEmpty,
    /// More distinct sortie keys than one request may name.
    SortieKeysTooMany {
        limit: usize,
        count: usize,
    },
    InvalidSortieKey {
        value: String,
    },
    /// The index or the cache could not be read, so the answer would be a guess.
    RecordsUnavailable,
    /// A deletion or orphan removal reason that is empty, too long, or holds a control character.
    InvalidReason,
    NoSortiesChosen,
    TooManySorties {
        max: usize,
    },
    SortieDeletionInProgress,
    /// The vehicle original was released, or may have been: the GCS copy is the only copy.
    LastCopyUnconfirmed {
        release_state: release::SortieReleaseState,
    },
    /// A delete named a generation the archive no longer holds.
    DeleteGenerationChanged {
        held: u64,
    },
    ArchiveCheckRunning {
        depth: check::CheckDepth,
    },
    ArchiveCheckNotRunning,
    TooManyPaths {
        max: usize,
    },
    SortieExportInProgress,
    SortieImportInProgress,
    /// `error` about one sortie of a batch, with its key in the params.
    ForSortie {
        device_id: String,
        sortie_id: String,
        error: Box<RecordsError>,
    },
    SortieExportTooLarge {
        entries: u64,
        bytes: u64,
    },
    /// A request part only an admin may send, such as `accept_signer`.
    AdminRequired,
    LengthRequired,
    ArchiveTooLarge {
        max: u64,
    },
    UploadTimeout,
    /// The upload ended before or after its Content-Length.
    UploadIncomplete,
    ArchiveSignatureInvalid,
    ArchiveInvalid {
        reason: &'static str,
    },
    ArchiveVersionUnsupported {
        version: u32,
        max: u32,
    },
    ArchiveCorrupt {
        entry: String,
    },
    /// The archive verified under a key this GCS does not trust, and no admin named it.
    ArchiveSignerUnknown {
        signer_fingerprint: String,
        claimed_gcs_id: String,
    },
    ArchiveImportRunning,
    /// The lineage kind is not in the vocabulary, or the id does not name a node of that kind.
    InvalidLineageNode {
        kind: String,
        id: String,
    },
    /// The held sortie indexes no file at the path, compared exactly.
    SortieFileNotHeld {
        path: String,
    },
    /// The archived copy of an indexed file is missing, of another size, or unreadable.
    SortieFileDamaged {
        path: String,
        problem: check::FileProblemKind,
    },
    /// No live ticket: never issued, expired, or its file no longer indexed at the same hash.
    UnknownFileTicket,
    /// A patrol route key that is not 32 lowercase hex digits.
    InvalidRouteKey {
        value: String,
    },
    /// The held sortie is not a run of the patrol route.
    PatrolRunNotFound {
        device_id: String,
        sortie_id: String,
    },
    /// No field analysis includes the sortie.
    FieldAnalysisNotFound,
    /// The flown upload carries no capture manifest.
    NotWorldCapture,
    /// No upload record can be read for the sortie's flight.
    PlanUnknown,
    /// `missing` capture files of the sortie are not held.
    PhotosNotHeld {
        missing: u64,
    },
    /// The sorties belong to more than one capture.
    DifferentCaptures,
    /// Every sortie named is a reshoot of a capture none of them is.
    NoOriginalCapture,
    /// The body is not a `StartFieldAnalysis`.
    BadRequest,
    /// This process saw no flight of the vehicle.
    InFlightAnalysisNotFound,
    /// A path sysid outside 1..=250.
    InvalidSysid,
}

impl RecordsError {
    /// `error` about the sortie `key` names, which the params then carry.
    pub(crate) fn for_sortie(key: &index::SortieKeyRef, error: RecordsError) -> RecordsError {
        RecordsError::ForSortie {
            device_id: key.device_id.clone(),
            sortie_id: key.sortie_id.clone(),
            error: Box::new(error),
        }
    }
}

impl DomainError for RecordsError {
    fn code(&self) -> &'static str {
        match self {
            RecordsError::UnknownVehicle => "unknown_vehicle",
            RecordsError::DeviceNotPaired => "device_not_paired",
            RecordsError::VehicleArmed { .. } => "vehicle_armed",
            RecordsError::CompanionUnreachable => "companion_unreachable",
            RecordsError::CompanionListingFailed => "companion_listing_failed",
            RecordsError::SortieNotOnVehicle => "sortie_not_on_vehicle",
            RecordsError::UnknownSortieFile => "unknown_sortie_file",
            RecordsError::NoFilesChosen => "no_files_chosen",
            RecordsError::RetrievalInProgress => "retrieval_in_progress",
            RecordsError::GenerationRegressed { .. } => "sortie_generation_regressed",
            RecordsError::StorageInsufficient { .. } => "gcs_storage_insufficient",
            RecordsError::UnknownRetrieval => "unknown_retrieval",
            RecordsError::RetrievalFinished => "retrieval_finished",
            RecordsError::InvalidQuery => "invalid_query",
            RecordsError::Storage => "internal_error",
            RecordsError::SortieNotHeld => "sortie_not_held",
            RecordsError::ReleaseInProgress => "release_in_progress",
            RecordsError::ReleaseGenerationStale { .. } => "release_generation_stale",
            RecordsError::SortiePartiallyDownloaded => "sortie_partially_downloaded",
            RecordsError::SortieNotVerified { .. } => "sortie_not_verified",
            RecordsError::ReleaseRefusedNewerGeneration { .. } => {
                "release_refused_newer_generation"
            }
            RecordsError::SortieLogPending => "sortie_log_pending",
            RecordsError::SortieChanged => "sortie_changed",
            RecordsError::SortieReleasedElsewhere { .. } => "sortie_released_elsewhere",
            RecordsError::ReleaseUnknown { .. } => "release_unknown",
            RecordsError::ReleaseNotApplied { .. } => "release_not_applied",
            RecordsError::CompanionYieldUnsupported => "companion_yield_unsupported",
            RecordsError::CompanionYieldFailed { .. } => "companion_yield_failed",
            RecordsError::SortieKeysEmpty => "sortie_keys_empty",
            RecordsError::SortieKeysTooMany { .. } => "sortie_keys_too_many",
            RecordsError::InvalidSortieKey { .. } => "invalid_sortie_key",
            RecordsError::RecordsUnavailable => "records_unavailable",
            RecordsError::InvalidReason => "invalid_reason",
            RecordsError::NoSortiesChosen => "no_sorties_chosen",
            RecordsError::TooManySorties { .. } => "too_many_sorties",
            RecordsError::SortieDeletionInProgress => "sortie_deletion_in_progress",
            RecordsError::LastCopyUnconfirmed { .. } => "last_copy_unconfirmed",
            RecordsError::DeleteGenerationChanged { .. } => "sortie_changed",
            RecordsError::ArchiveCheckRunning { .. } => "archive_check_running",
            RecordsError::ArchiveCheckNotRunning => "archive_check_not_running",
            RecordsError::TooManyPaths { .. } => "too_many_paths",
            RecordsError::SortieExportInProgress => "sortie_export_in_progress",
            RecordsError::SortieImportInProgress => "sortie_import_in_progress",
            RecordsError::ForSortie { error, .. } => error.code(),
            RecordsError::SortieExportTooLarge { .. } => "sortie_export_too_large",
            RecordsError::AdminRequired => "forbidden",
            RecordsError::LengthRequired => "length_required",
            RecordsError::ArchiveTooLarge { .. } => "archive_too_large",
            RecordsError::UploadTimeout => "upload_timeout",
            RecordsError::UploadIncomplete => "upload_incomplete",
            RecordsError::ArchiveSignatureInvalid => "archive_signature_invalid",
            RecordsError::ArchiveInvalid { .. } => "archive_invalid",
            RecordsError::ArchiveVersionUnsupported { .. } => "archive_version_unsupported",
            RecordsError::ArchiveCorrupt { .. } => "archive_corrupt",
            RecordsError::ArchiveSignerUnknown { .. } => "archive_signer_unknown",
            RecordsError::ArchiveImportRunning => "archive_import_running",
            RecordsError::InvalidLineageNode { .. } => "invalid_lineage_node",
            RecordsError::SortieFileNotHeld { .. } => "sortie_file_not_held",
            RecordsError::SortieFileDamaged { .. } => "sortie_file_damaged",
            RecordsError::UnknownFileTicket => "unknown_file_ticket",
            RecordsError::InvalidRouteKey { .. } => "invalid_route_key",
            RecordsError::PatrolRunNotFound { .. } => "patrol_run_not_found",
            RecordsError::FieldAnalysisNotFound => "field_analysis_not_found",
            RecordsError::NotWorldCapture => "not_world_capture",
            RecordsError::PlanUnknown => "plan_unknown",
            RecordsError::PhotosNotHeld { .. } => "photos_not_held",
            RecordsError::DifferentCaptures => "different_captures",
            RecordsError::NoOriginalCapture => "no_original_capture",
            RecordsError::BadRequest => "bad_request",
            RecordsError::InFlightAnalysisNotFound => "in_flight_analysis_not_found",
            RecordsError::InvalidSysid => "invalid_sysid",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RecordsError::ForSortie { error, .. } => error.status(),
            RecordsError::AdminRequired => StatusCode::FORBIDDEN,
            RecordsError::LengthRequired => StatusCode::LENGTH_REQUIRED,
            RecordsError::ArchiveTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            RecordsError::UploadTimeout => StatusCode::REQUEST_TIMEOUT,
            RecordsError::ArchiveSignatureInvalid
            | RecordsError::ArchiveInvalid { .. }
            | RecordsError::ArchiveVersionUnsupported { .. }
            | RecordsError::ArchiveCorrupt { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            RecordsError::UnknownVehicle
            | RecordsError::DeviceNotPaired
            | RecordsError::SortieNotOnVehicle
            | RecordsError::UnknownRetrieval
            | RecordsError::SortieNotHeld
            | RecordsError::SortieFileNotHeld { .. }
            | RecordsError::UnknownFileTicket
            | RecordsError::PatrolRunNotFound { .. }
            | RecordsError::FieldAnalysisNotFound
            | RecordsError::InFlightAnalysisNotFound => StatusCode::NOT_FOUND,
            RecordsError::UnknownSortieFile
            | RecordsError::NoFilesChosen
            | RecordsError::InvalidQuery
            | RecordsError::InvalidReason
            | RecordsError::NoSortiesChosen
            | RecordsError::TooManySorties { .. }
            | RecordsError::TooManyPaths { .. }
            | RecordsError::SortieExportTooLarge { .. }
            | RecordsError::UploadIncomplete
            | RecordsError::BadRequest
            | RecordsError::InvalidSysid => StatusCode::BAD_REQUEST,
            RecordsError::VehicleArmed { .. }
            | RecordsError::RetrievalInProgress
            | RecordsError::GenerationRegressed { .. }
            | RecordsError::StorageInsufficient { .. }
            | RecordsError::RetrievalFinished
            | RecordsError::ReleaseInProgress
            | RecordsError::ReleaseGenerationStale { .. }
            | RecordsError::SortiePartiallyDownloaded
            | RecordsError::SortieNotVerified { .. }
            | RecordsError::ReleaseRefusedNewerGeneration { .. }
            | RecordsError::SortieLogPending
            | RecordsError::SortieChanged
            | RecordsError::SortieReleasedElsewhere { .. }
            | RecordsError::SortieDeletionInProgress
            | RecordsError::LastCopyUnconfirmed { .. }
            | RecordsError::DeleteGenerationChanged { .. }
            | RecordsError::ArchiveCheckRunning { .. }
            | RecordsError::ArchiveCheckNotRunning
            | RecordsError::SortieExportInProgress
            | RecordsError::SortieImportInProgress
            | RecordsError::ArchiveSignerUnknown { .. }
            | RecordsError::ArchiveImportRunning
            | RecordsError::SortieFileDamaged { .. }
            | RecordsError::NotWorldCapture
            | RecordsError::PlanUnknown
            | RecordsError::PhotosNotHeld { .. } => StatusCode::CONFLICT,
            RecordsError::CompanionListingFailed
            | RecordsError::ReleaseUnknown { .. }
            | RecordsError::ReleaseNotApplied { .. }
            | RecordsError::CompanionYieldUnsupported
            | RecordsError::CompanionYieldFailed { .. } => StatusCode::BAD_GATEWAY,
            RecordsError::SortieKeysEmpty
            | RecordsError::SortieKeysTooMany { .. }
            | RecordsError::InvalidSortieKey { .. }
            | RecordsError::InvalidLineageNode { .. }
            | RecordsError::InvalidRouteKey { .. }
            | RecordsError::DifferentCaptures
            | RecordsError::NoOriginalCapture => StatusCode::UNPROCESSABLE_ENTITY,
            RecordsError::CompanionUnreachable | RecordsError::RecordsUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            RecordsError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> simi_http::Params {
        let params = match self {
            RecordsError::VehicleArmed { reason } => {
                serde_json::json!({ "reason": reason.as_str() })
            }
            RecordsError::StorageInsufficient { needed, free } => {
                serde_json::json!({ "needed_bytes": needed, "free_bytes": free })
            }
            RecordsError::GenerationRegressed { held, offered } => {
                serde_json::json!({ "held_generation": held, "offered_generation": offered })
            }
            RecordsError::ReleaseGenerationStale { held, requested } => {
                serde_json::json!({ "held_generation": held, "requested_generation": requested })
            }
            RecordsError::SortieNotVerified { path, problem } => match path {
                Some(path) => serde_json::json!({ "path": path, "problem": problem.as_str() }),
                None => serde_json::json!({ "problem": problem.as_str() }),
            },
            RecordsError::ReleaseRefusedNewerGeneration { held, vehicle } => {
                serde_json::json!({ "held_generation": held, "vehicle_generation": vehicle })
            }
            RecordsError::SortieReleasedElsewhere {
                vehicle_generation: Some(generation),
            } => serde_json::json!({ "vehicle_generation": generation }),
            RecordsError::ReleaseUnknown { release_id, reason } => {
                serde_json::json!({ "release_id": release_id, "reason": reason })
            }
            RecordsError::ReleaseNotApplied { release_id } => {
                serde_json::json!({ "release_id": release_id })
            }
            RecordsError::CompanionYieldFailed { reason } => {
                serde_json::json!({ "reason": reason.as_str() })
            }
            RecordsError::SortieKeysTooMany { limit, count } => {
                serde_json::json!({ "limit": limit, "count": count })
            }
            RecordsError::InvalidSortieKey { value } | RecordsError::InvalidRouteKey { value } => {
                serde_json::json!({ "value": value })
            }
            RecordsError::PatrolRunNotFound {
                device_id,
                sortie_id,
            } => serde_json::json!({ "device_id": device_id, "sortie_id": sortie_id }),
            RecordsError::InvalidLineageNode { kind, id } => {
                serde_json::json!({ "kind": kind, "id": id })
            }
            RecordsError::InvalidReason => {
                serde_json::json!({ "min_chars": delete::REASON_MIN_CHARS, "max_chars": delete::REASON_MAX_CHARS })
            }
            RecordsError::TooManySorties { max } | RecordsError::TooManyPaths { max } => {
                serde_json::json!({ "max": max })
            }
            RecordsError::LastCopyUnconfirmed { release_state } => {
                serde_json::json!({ "release_state": release_state })
            }
            RecordsError::DeleteGenerationChanged { held } => {
                serde_json::json!({ "held_generation": held })
            }
            RecordsError::ArchiveCheckRunning { depth } => serde_json::json!({ "depth": depth }),
            RecordsError::ForSortie {
                device_id,
                sortie_id,
                error,
            } => {
                let mut params = error.params();
                params.insert("device_id".to_owned(), serde_json::json!(device_id));
                params.insert("sortie_id".to_owned(), serde_json::json!(sortie_id));
                return params;
            }
            RecordsError::SortieExportTooLarge { entries, bytes } => serde_json::json!({
                "entries": entries,
                "bytes": bytes,
                "max_entries": record_api::archive::MAX_ENTRIES,
                "max_bytes": record_api::archive::MAX_TOTAL_BYTES,
            }),
            RecordsError::ArchiveTooLarge { max } => serde_json::json!({ "max": max }),
            RecordsError::ArchiveInvalid { reason } => serde_json::json!({ "reason": reason }),
            RecordsError::ArchiveVersionUnsupported { version, max } => {
                serde_json::json!({ "version": version, "max": max })
            }
            RecordsError::ArchiveCorrupt { entry } => serde_json::json!({ "entry": entry }),
            RecordsError::SortieFileNotHeld { path } => serde_json::json!({ "path": path }),
            RecordsError::PhotosNotHeld { missing } => serde_json::json!({ "missing": missing }),
            RecordsError::SortieFileDamaged { path, problem } => {
                serde_json::json!({ "path": path, "problem": problem })
            }
            RecordsError::ArchiveSignerUnknown {
                signer_fingerprint,
                claimed_gcs_id,
            } => serde_json::json!({
                "signer_fingerprint": signer_fingerprint,
                "claimed_gcs_id": claimed_gcs_id,
            }),
            _ => return simi_http::Params::new(),
        };
        match params {
            serde_json::Value::Object(params) => params,
            _ => simi_http::Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "companion_log_pull_yield_yield_flight_log_companion_agent_not_configured",
            "companion_retrieval_listed_offer_unknown_sortie",
            "companion_retrieval_source_companion_agent_not_configured",
            "companion_retrieval_storage_gcs_storage_unknown",
            "http_companion_log_pull_yield_parse_log_pull_yield_companion_yield_invalid",
            "http_companion_log_pull_yield_yield_log_pull_companion_unreachable",
            "http_companion_log_pull_yield_yield_log_pull_companion_yield_failed",
            "http_companion_log_pull_yield_yield_log_pull_companion_yield_unsupported",
            "flown_track_terrain_flown_track_bbox_track_no_position",
            "flown_track_terrain_profile_flown_track_sync_terrain_arm_elevation_unknown",
            "flown_track_terrain_profile_flown_track_sync_track_no_position",
            "data_lineage_get_lineage_storage_unavailable",
            "data_lineage_get_lineage_unknown_lineage",
            "http_companion_retrieval_fetch_chunk_companion_unreachable",
            "http_companion_retrieval_fetch_chunk_content_range_mismatch",
            "http_companion_retrieval_fetch_chunk_invalid_sortie_file",
            "http_companion_retrieval_fetch_chunk_range_not_honored",
            "http_companion_retrieval_fetch_chunk_sortie_chunk_too_large",
            "http_companion_retrieval_fetch_chunk_sortie_fetch_failed",
            "http_companion_retrieval_fetch_chunk_sortie_hash_header_mismatch",
            "http_companion_retrieval_list_sorties_companion_unreachable",
            "http_companion_retrieval_list_sorties_companion_unreachable_2",
            "http_companion_retrieval_list_sorties_invalid_sortie_listing",
            "http_companion_retrieval_list_sorties_invalid_sortie_listing_2",
            "http_companion_retrieval_list_sorties_sortie_schema_unsupported",
            "http_companion_retrieval_release_generation_mismatch",
            "http_companion_retrieval_release_sortie_release_failed",
            "http_companion_retrieval_release_sortie_release_failed_2",
            "http_companion_retrieval_release_sortie_release_failed_3",
            "http_companion_retrieval_release_sortie_release_invalid",
            "http_companion_retrieval_vehicle_storage_companion_unreachable",
            "http_companion_retrieval_vehicle_storage_companion_unreachable_2",
            "http_companion_retrieval_vehicle_storage_vehicle_storage_unknown",
            "companion_retrieval_arm_block_vehicle_arm_state_unknown",
            "companion_retrieval_arm_block_vehicle_arm_state_unknown_2",
            "companion_retrieval_arm_block_vehicle_arm_state_unknown_3",
            "companion_retrieval_arm_block_vehicle_armed",
            "companion_retrieval_arm_block_vehicle_armed_2",
            "companion_retrieval_cancel_retrieval_storage_failed",
            "companion_retrieval_cancel_unknown_retrieval",
            "companion_retrieval_enqueue_invalid_sortie",
            "companion_retrieval_enqueue_invalid_sortie_2",
            "companion_retrieval_enqueue_retrieval_in_progress",
            "companion_retrieval_enqueue_retrieval_owned_by_operator",
            "companion_retrieval_enqueue_retrieval_storage_failed",
            "companion_retrieval_interruption_retrieval_cancelled",
            "companion_retrieval_interruption_retrieval_paused",
            "companion_retrieval_pause_retrieval_not_pausable",
            "companion_retrieval_pause_retrieval_storage_failed",
            "companion_retrieval_pause_unknown_retrieval",
            "companion_retrieval_refuse_newer_generation_release_refused_newer_generation",
            "companion_retrieval_refuse_newer_generation_retrieval_storage_failed",
            "companion_retrieval_release_retrieval_device_mismatch",
            "companion_retrieval_release_retrieval_storage_failed",
            "companion_retrieval_release_sortie_changed",
            "companion_retrieval_release_sortie_log_pending",
            "companion_retrieval_release_sortie_not_verified",
            "companion_retrieval_release_sortie_not_verified_2",
            "companion_retrieval_release_sortie_partially_downloaded",
            "companion_retrieval_release_unknown_retrieval",
            "companion_retrieval_resume_retrieval_device_mismatch",
            "companion_retrieval_resume_retrieval_not_resumable",
            "companion_retrieval_resume_retrieval_storage_failed",
            "companion_retrieval_resume_sortie_changed",
            "companion_retrieval_resume_unknown_retrieval",
            "companion_retrieval_retrieve_file_sortie_hash_mismatch",
            "companion_retrieval_retrieve_file_sortie_size_mismatch",
            "companion_retrieval_retrieve_file_sortie_truncated",
            "companion_retrieval_retrieve_retrieval_device_mismatch",
            "companion_retrieval_retrieve_retrieval_storage_failed",
            "companion_retrieval_retrieve_retrieval_storage_failed_2",
            "companion_retrieval_retrieve_sortie_changed",
            "companion_retrieval_run_guarded_retrieval_result_unknown",
            "companion_retrieval_storage_block_gcs_storage_insufficient",
            "flight_events_list_flight_events_storage_unavailable",
            "flight_events_time_window_invalid_time_range",
            "flight_records_delete_sortie_archive_unwritable",
            "flight_records_delete_sortie_reason_required",
            "flight_records_delete_sortie_sortie_retrieval_running",
            "flight_records_delete_sortie_storage_unavailable",
            "flight_records_delete_sortie_unknown_sortie",
            "flight_records_get_sortie_efficiency_storage_unavailable",
            "flight_records_get_sortie_efficiency_unknown_sortie",
            "flight_records_get_sortie_file_by_ticket_unknown_file_ticket",
            "flight_records_get_sortie_plan_storage_unavailable",
            "flight_records_get_sortie_plan_unknown_sortie",
            "flight_records_get_sortie_storage_unavailable",
            "flight_records_get_sortie_storage_unavailable_2",
            "flight_records_get_sortie_track_storage_unavailable",
            "flight_records_get_sortie_track_unknown_sortie",
            "flight_records_get_sortie_unknown_sortie",
            "flight_records_indexed_file_storage_unavailable",
            "flight_records_indexed_file_unknown_sortie_file",
            "flight_records_list_sortie_days_invalid_day_range",
            "flight_records_parse_ids_invalid_sortie_id",
            "flight_records_parse_ids_sortie_ids_empty",
            "flight_records_parse_ids_sortie_ids_too_many",
            "postgres_flight_event_store_record_invalid_event",
            "sortie_capture_check_get_sortie_capture_check_storage_unavailable",
            "sortie_capture_check_get_sortie_group_capture_check_invalid_input",
            "sortie_capture_check_get_sortie_group_capture_check_storage_unavailable",
            "sortie_capture_check_storage_unavailable",
            "sortie_capture_check_unknown_sortie",
            "sortie_terrain_track_storage_unavailable",
            "sortie_terrain_track_unknown_sortie",
            // A group the engine cannot judge comes back as a `GroupRefusal` in the judgment body.
            "sortie_capture_check_analysis_group_refusal_group_oblique_mixed_with_nadir",
            "sortie_group_judgment_inputs_group_judgment_inputs_group_too_large",
            "sortie_group_judgment_inputs_group_judgment_inputs_group_too_large_2",
            "sortie_group_judgment_inputs_group_judgment_inputs_group_too_many_photos",
            "sortie_group_judgment_inputs_group_judgment_inputs_group_too_small",
            "sortie_group_judgment_inputs_group_judgment_inputs_group_too_small_2",
            "sortie_group_judgment_inputs_group_judgment_inputs_unknown_sortie",
            "sortie_group_judgment_inputs_refuse_shape_group_not_connected",
            "sortie_group_judgment_inputs_refuse_shape_group_too_wide",
            "sortie_group_judgment_inputs_refuse_unusable_group_member_without_camera",
            "sortie_group_judgment_inputs_refuse_unusable_group_member_without_plan",
            "sortie_group_judgment_inputs_storage_down_storage_unavailable",
            // Internal to the derived cache; a failed read answers `records_unavailable`.
            "postgres_capture_materials_ingest_archive_unreadable",
            "postgres_capture_materials_ingest_decode_worker_failed",
            "postgres_capture_materials_ingest_material_not_storable",
            "postgres_capture_materials_ingest_series_stale",
            "postgres_sortie_series_ingest_archive_unreadable",
            "postgres_sortie_series_ingest_decode_worker_failed",
            "postgres_sortie_series_ingest_series_not_storable",
            "postgres_sortie_series_prepare_archive_unreadable",
            "postgres_sortie_series_prepare_archive_unreadable_2",
            "postgres_sortie_series_replace_series_busy",
            "postgres_sortie_series_replace_series_stale",
            "postgres_video_samples_ingest_decode_worker_failed",
        ]
    }
}

impl From<StoreError> for RecordsError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "ops records store failed");
        RecordsError::Storage
    }
}

impl std::fmt::Display for RecordsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl IntoResponse for RecordsError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

/// One id per flight-event table: a backup's watermark, or where a prune stopped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlightIds {
    pub gcs_events: i64,
    pub message_log: i64,
}

/// What one [`prune_flight_events_before`] batch did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlightPruned {
    pub deleted: usize,
    /// Rows past the cutoff it looked at, deleted or kept. Fewer than the limit means nothing
    /// past `after` is left to look at.
    pub examined: usize,
    /// Pass it as `after` to the next batch, so kept rows are not looked at again.
    pub after: FlightIds,
}

/// Deletes `gcs_events` rows, then `message_log` rows, stamped before `cutoff_ms`, with an id
/// above `after` and at most `max_ids`, looking at `limit` rows at most. It keeps a row that lies
/// in the armed window `[armed_at_ms, disarmed_at_ms or armed_at_ms]` of a held sortie of its own
/// sysid, because sorties are kept forever, and a `clock_anchor` row within
/// [`archive_io::ANCHOR_READ_MARGIN_MS`] of that window, because an export places the sortie's
/// photos with it. It never deletes a table's newest row, so SQLite
/// cannot give a deleted id to the next row below a backup's watermark. Only the retention job
/// calls it, and it audits the deletion in the same transaction.
pub fn prune_flight_events_before(
    tx: &rusqlite::Transaction<'_>,
    cutoff_ms: i64,
    max_ids: FlightIds,
    after: FlightIds,
    limit: usize,
) -> Result<FlightPruned, StoreError> {
    let windows = held_windows(tx)?;
    let mut pruned = FlightPruned {
        deleted: 0,
        examined: 0,
        after,
    };
    let tables = [
        (
            "SELECT id, sysid, at_wall, kind = 'clock_anchor' FROM gcs_events
             WHERE id > ?1 AND id <= ?2 AND id < (SELECT MAX(id) FROM gcs_events)
                 AND at_wall < ?3
             ORDER BY id LIMIT ?4",
            "DELETE FROM gcs_events WHERE id = ?1",
        ),
        (
            "SELECT id, sysid, at_wall, FALSE FROM message_log
             WHERE id > ?1 AND id <= ?2 AND id < (SELECT MAX(id) FROM message_log)
                 AND at_wall < ?3
             ORDER BY id LIMIT ?4",
            "DELETE FROM message_log WHERE id = ?1",
        ),
    ];
    for (index, (select, delete)) in tables.into_iter().enumerate() {
        let room = limit - pruned.examined;
        if room == 0 {
            break;
        }
        let (cursor, max_id) = if index == 0 {
            (&mut pruned.after.gcs_events, max_ids.gcs_events)
        } else {
            (&mut pruned.after.message_log, max_ids.message_log)
        };
        let rows = tx
            .prepare(select)?
            .query_map(
                (
                    *cursor,
                    max_id,
                    cutoff_ms,
                    i64::try_from(room).unwrap_or(i64::MAX),
                ),
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let mut delete = tx.prepare(delete)?;
        for (id, sysid, at_wall, anchor) in &rows {
            let margin = if *anchor {
                archive_io::ANCHOR_READ_MARGIN_MS
            } else {
                0
            };
            let kept = sysid
                .and_then(|sysid| windows.get(&sysid))
                .is_some_and(|spans| {
                    spans.iter().any(|(from, to)| {
                        (from.saturating_sub(margin)..=to.saturating_add(margin)).contains(at_wall)
                    })
                });
            if !kept {
                delete.execute([id])?;
                pruned.deleted += 1;
            }
            *cursor = *id;
        }
        pruned.examined += rows.len();
    }
    Ok(pruned)
}

/// The armed windows of held sorties with a sysid and an arm time, per sysid.
fn held_windows(
    tx: &rusqlite::Transaction<'_>,
) -> Result<std::collections::HashMap<i64, Vec<(i64, i64)>>, StoreError> {
    let mut windows: std::collections::HashMap<i64, Vec<(i64, i64)>> =
        std::collections::HashMap::new();
    let mut statement = tx.prepare(
        "SELECT sysid, armed_at_ms, COALESCE(disarmed_at_ms, armed_at_ms) FROM sorties
         WHERE sysid IS NOT NULL AND armed_at_ms IS NOT NULL",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (sysid, from, to) = row?;
        windows.entry(sysid).or_default().push((from, to));
    }
    Ok(windows)
}

/// Rows per page when the request names no limit, and the most it may name.
const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 500;

fn page_limit(requested: Option<u32>) -> u32 {
    requested.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

fn unix_ms(at: SystemTime) -> i64 {
    match at.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// Microseconds from `epoch` to `at`, negative for a stamp taken before the recorder started.
fn mono_us(epoch: Instant, at: Instant) -> i64 {
    let micros = |d: std::time::Duration| i64::try_from(d.as_micros()).unwrap_or(i64::MAX);
    match at.checked_duration_since(epoch) {
        Some(after) => micros(after),
        None => -micros(epoch.duration_since(at)),
    }
}

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![simi_http::situations_of::<crate::RecordsError>()]
}
