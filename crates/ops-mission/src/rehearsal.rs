//! A rehearsal before the upload (MIS-44): one lane of a saved plan revision, made for one vehicle
//! by the upload's own steps, flown by the paired Studio in simulation. Nothing is written to the
//! vehicle. Each rehearsal leaves a row in `rehearsals` before Studio is called; the upload of the
//! same revision, lane and vehicle carries the newest result and asks for an acknowledgement after
//! a failure.
//!
//! The paired Studio, the vehicle's linked design and the imported world packages are ports the
//! assembly plugs in.

pub mod http;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use design_api::VehicleDesignRef;
use ops_api::Sysid;
use ops_api::link::BoxFuture;
use serde::Serialize;
use sim_api::rehearsal::{RehearsalId, RehearsalPort, RehearsalResult};
use simi_http::Routes;
use simi_store::{Store, StoreError};
use tokio::sync::watch;
use utoipa::ToSchema;
use world_api::manifest::GeoPoint;

use crate::upload::http::UploadApi;

/// How often a running rehearsal rechecks the pairing and reads Studio's progress.
pub const POLL_EVERY: Duration = Duration::from_secs(5);
/// One exchange with Studio gives up after this.
pub const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);
/// Exchanges in a row without an answer, `start` included, that end a rehearsal
/// `studio_unreachable`. A count, not a time.
pub const UNREACHABLE_GRACE: u32 = 12;
/// A rehearsal still unfinished this long after its request ends `rehearsal_timeout`.
pub const DEADLINE: Duration = Duration::from_secs(2 * 60 * 60);
/// Airspace zones in the path's box a request may carry. More is refused, never truncated.
pub const MAX_ZONES: usize = 1000;

// ---------------------------------------------------------------------------------------------
// Ports.

/// The Studio this GCS paired with, as the rehearsal reaches it.
pub trait StudioPairing: Send + Sync {
    /// The newest live pairing.
    fn paired(&self) -> BoxFuture<'_, Result<Pairing, PairingUnavailable>>;

    /// Studio's rehearsal operations at `studio.addr`, over mutual TLS pinned to
    /// `studio.fingerprint`.
    fn port(&self, studio: &PairedStudio) -> Box<dyn RehearsalPort>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pairing {
    /// No live pairing.
    None,
    /// A live pairing whose Studio announced no rehearsal listener.
    NoAddress,
    Paired(PairedStudio),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedStudio {
    /// The pairing's Studio name.
    pub name: String,
    /// Hex SHA-256 of the Studio certificate pinned at pairing.
    pub fingerprint: String,
    pub addr: SocketAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingUnavailable;

/// The vehicle design the registry links to a vehicle.
pub trait RehearsalDesigns: Send + Sync {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<VehicleDesignRef>, DesignUnavailable>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesignUnavailable;

/// The imported world packages.
pub trait RehearsalWorlds: Send + Sync {
    fn packages(&self) -> BoxFuture<'_, Result<Vec<WorldPackage>, WorldsUnavailable>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorldPackage {
    pub id: String,
    pub extent: Vec<GeoPoint>,
    /// Unix milliseconds.
    pub imported_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorldsUnavailable;

/// What the routes need: the upload's vehicle, terrain, fences, airspace and safety, and the
/// rehearsal's own ports. Cheap to clone.
#[derive(Clone)]
pub struct RehearsalApi {
    pub upload: UploadApi,
    pub pairing: Arc<dyn StudioPairing>,
    pub designs: Arc<dyn RehearsalDesigns>,
    pub worlds: Arc<dyn RehearsalWorlds>,
}

// ---------------------------------------------------------------------------------------------
// The view.

/// One rehearsal as `GET /missions/{key}/rehearsals` lists it, `POST` answers it, and the stream
/// sends it as `ops` `rehearsal`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RehearsalView {
    pub id: RehearsalId,
    pub library_key: String,
    pub revision: u32,
    pub lane_id: Option<String>,
    pub sysid: u8,
    /// The paired Studio's name.
    pub studio: String,
    /// The user name of who asked.
    pub requested_by: String,
    /// Unix milliseconds.
    pub requested_at_ms: i64,
    /// Unix milliseconds. `null` while `running` or `interrupted`.
    pub finished_at_ms: Option<i64>,
    /// `unverified`: Studio got no zone the GCS could not check, so a pass says nothing about the
    /// airspace.
    pub airspace_coverage: AirspaceCoverage,
    pub status: RehearsalStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AirspaceCoverage {
    Verified,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RehearsalStatus {
    Running {
        phase: RunningPhase,
        #[serde(skip_serializing_if = "Option::is_none")]
        elapsed_s: Option<f64>,
    },
    Passed {
        result: RehearsalResult,
    },
    Failed {
        result: RehearsalResult,
        reasons: Vec<FailReason>,
    },
    Error {
        code: String,
        /// `studio_refused`: Studio's own code.
        #[serde(skip_serializing_if = "Option::is_none")]
        studio_code: Option<String>,
        /// `studio_refused`: Studio's HTTP status.
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunningPhase {
    Sending,
    Queued,
    Flying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FailReason {
    Incomplete,
    FenceBreach,
    AirspaceHit,
    TerrainClearance,
    StructureClearance,
}

/// Every rehearsal this process moved, as the stream sends them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RehearsalBook {
    views: Vec<RehearsalView>,
}

impl RehearsalBook {
    pub fn views(&self) -> &[RehearsalView] {
        &self.views
    }
}

// ---------------------------------------------------------------------------------------------
// The service.

/// The rehearsal routes and the book the stream reads. Cheap to clone.
#[derive(Clone)]
pub struct Rehearsals {
    #[expect(dead_code, reason = "G4-27 scaffold: the implementation reads it")]
    api: RehearsalApi,
    book: Arc<watch::Sender<RehearsalBook>>,
}

impl Rehearsals {
    pub fn new(api: RehearsalApi) -> Rehearsals {
        Rehearsals {
            api,
            book: Arc::new(watch::Sender::new(RehearsalBook::default())),
        }
    }

    /// `POST` and `GET /missions/{key}/rehearsals`, nested under `/api/ops/v1`.
    pub fn routes(&self) -> Routes {
        http::routes(self.clone())
    }

    pub fn subscribe(&self) -> watch::Receiver<RehearsalBook> {
        self.book.subscribe()
    }
}

/// At start, before the routes serve: every row a previous run left `running` becomes
/// `interrupted`.
pub async fn mark_interrupted(store: &Store) -> Result<(), StoreError> {
    let _ = store;
    todo!("G4-27: running rows become interrupted")
}
