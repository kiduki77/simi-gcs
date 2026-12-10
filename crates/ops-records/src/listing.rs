//! A vehicle's sorties and their download state (spec REC-16): what the companion lists, joined
//! with what the index holds. The companion is reached through [`CompanionSortiesPort`], which the
//! assembly implements over the signed agent client.
//!
//! When the companion cannot be read, the answer still comes from the last listing read and the
//! index, and says why and since when.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::Json;
use axum::extract::{Path, State};
use ops_api::Sysid;
use serde::Serialize;
use simi_http::BoxFuture;
use simi_store::{Store, StoreError};
use utoipa::ToSchema;

use crate::auto::LandingBook;
use crate::auto::LandingRetrieval;
use crate::index::{
    self, ArchiveState, DeviceId, EndReason, Holding, IndexedSortie, SortieFile, SortieId,
};
use crate::release::{SortieReleaseState, release_states};
use crate::{RecordsError, unix_ms};
use tokio::sync::watch;

/// The companion's sortie listing, as the assembly reads it from the paired agent.
pub trait CompanionSortiesPort: Send + Sync + 'static {
    fn list(&self, sysid: Sysid) -> BoxFuture<'_, CompanionListing>;
}

pub enum CompanionListing {
    /// No companion is paired for the sysid.
    NotPaired,
    Paired {
        device: DeviceId,
        listing: Result<OfferedSorties, ListingError>,
    },
}

/// A listing that read. Sorties the wire contract refused one by one are in `rejected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedSorties {
    pub sorties: Vec<OfferedSortie>,
    pub rejected: Vec<RejectedOffer>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedSortie {
    pub sortie: SortieId,
    pub generation: NonZeroU64,
    pub state: OfferState,
    pub end: EndReason,
    /// UTC milliseconds, only when the vehicle stamped it on GPS UTC.
    pub armed_at_ms: Option<i64>,
    pub disarmed_at_ms: Option<i64>,
    pub files: Vec<SortieFile>,
}

/// The vehicle's own state for a listed sortie. An open sortie is never listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OfferState {
    /// Landed, but the vehicle is still pulling the FC log, so the generation will rise.
    Closed,
    Complete,
    /// Closed without the FC log.
    Incomplete,
}

/// A sortie the listing named but the wire contract refused. The GCS shows it and never fetches it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RejectedOffer {
    /// Position in the agent's `sorties` array.
    pub index: u32,
    pub reason: OfferRejection,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OfferRejection {
    /// A required field is missing or malformed.
    Invalid,
    /// Two sorties carry the same id.
    DuplicateSortieId,
    /// Two files would be the same archive file on Windows.
    DuplicateFile,
    /// A file sits where another file needs a directory.
    FileUnderFile,
}

/// Why the companion's listing could not be read this time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ListingError {
    /// No connection, or no answer in time.
    Unreachable,
    /// The answer did not prove the paired device: the TLS pin or the response signature failed.
    ResponseForged,
    /// The companion answered, signed, with another status.
    CompanionFailed { status: u16 },
    /// Over 16 MiB, refused before reading further.
    ListingTooLarge,
    /// A listing schema version this GCS does not read.
    SchemaUnsupported,
    /// Signed, but not a listing.
    ListingInvalid,
}

/// Where a sortie stands between the vehicle and this GCS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    /// Only the vehicle has it.
    VehicleOnly,
    /// The GCS holds every file of the generation it holds.
    Downloaded,
    /// The GCS holds some files of the generation it holds.
    Partial,
    /// The vehicle lists a newer generation than the one held.
    NewerGenerationAvailable,
    /// This GCS released the vehicle's copy; only the archive holds it.
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VehicleSorties {
    pub sysid: u8,
    pub device_id: String,
    /// Whether the companion's listing read on this request.
    pub reachable: bool,
    /// Why it did not, when it did not.
    pub error: Option<ListingError>,
    /// When the listing the rows reflect was read, in UTC milliseconds. `null` when none ever read.
    pub checked_at_ms: Option<i64>,
    /// The vehicle's sorties in its order, then those only the GCS still holds, by id.
    pub sorties: Vec<VehicleSortie>,
    pub rejected: Vec<RejectedOffer>,
    /// Why the last landing's sortie was not auto-retrieved. `null` when nothing is missing.
    pub landing_retrieval: Option<LandingRetrieval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VehicleSortie {
    pub sortie_id: String,
    pub download_state: DownloadState,
    /// Whether the listing at `checked_at_ms` names it. `null` when no listing was ever read.
    pub on_vehicle: Option<bool>,
    pub vehicle_generation: Option<u64>,
    pub vehicle_state: Option<OfferState>,
    pub held_generation: Option<u64>,
    /// What the last archive check found, for a held sortie.
    pub archive: Option<ArchiveState>,
    pub end: EndReason,
    pub armed_at_ms: Option<i64>,
    pub disarmed_at_ms: Option<i64>,
    /// As the vehicle lists them, or as held when the vehicle does not list the sortie.
    pub files: Vec<SortieFile>,
    pub held_files: Vec<String>,
    /// Listed files the GCS does not hold with the same sha256.
    pub changed_files: Vec<String>,
    /// Over the release rows of the held generation: `released` if any is, else `unknown` if any
    /// is, else the latest row's state. `null` with no row.
    pub release_state: Option<SortieReleaseState>,
}

/// The listing route's state: the index, the companion port, and the last listing read from each
/// device.
#[derive(Clone)]
pub struct Sorties {
    store: Store,
    port: Arc<dyn CompanionSortiesPort>,
    seen: Arc<Mutex<HashMap<DeviceId, (i64, OfferedSorties)>>>,
    landing: watch::Receiver<LandingBook>,
}

impl Sorties {
    /// `store` must have `ops_records::MIGRATIONS` applied.
    pub fn new(
        store: Store,
        port: Arc<dyn CompanionSortiesPort>,
        landing: watch::Receiver<LandingBook>,
    ) -> Self {
        Self {
            store,
            port,
            seen: Arc::default(),
            landing,
        }
    }

    async fn of_vehicle(&self, sysid: Sysid) -> Result<VehicleSorties, RecordsError> {
        let CompanionListing::Paired { device, listing } = self.port.list(sysid).await else {
            return Err(RecordsError::DeviceNotPaired);
        };
        let error = listing.as_ref().err().copied();
        let seen = {
            let mut seen = self
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Ok(listing) = listing {
                seen.insert(device.clone(), (unix_ms(SystemTime::now()), listing));
            }
            seen.get(&device).cloned()
        };
        let index_device = device.clone();
        let (held, releases) = self
            .store
            .read(move |conn| {
                Ok::<_, StoreError>((
                    index::of_device(conn, &index_device)?,
                    release_states(conn, &index_device)?,
                ))
            })
            .await?;
        let (checked_at_ms, offered) = seen.unzip();
        let mut sorties = merge(offered.as_ref(), held);
        for sortie in &mut sorties {
            let held = SortieId::parse(&sortie.sortie_id)
                .zip(sortie.held_generation.and_then(NonZeroU64::new));
            sortie.release_state = held.and_then(|held| releases.get(&held).copied());
            if sortie.on_vehicle != Some(true)
                && sortie.release_state == Some(SortieReleaseState::Released)
            {
                sortie.download_state = DownloadState::Released;
            }
        }
        Ok(VehicleSorties {
            sysid: sysid.get(),
            device_id: device.to_string(),
            reachable: error.is_none(),
            error,
            checked_at_ms,
            sorties,
            rejected: offered.map(|offered| offered.rejected).unwrap_or_default(),
            landing_retrieval: self.landing.borrow().get(&sysid).copied(),
        })
    }
}

/// The vehicle's sorties in listing order, then the held ones it does not list.
fn merge(offered: Option<&OfferedSorties>, held: Vec<IndexedSortie>) -> Vec<VehicleSortie> {
    let mut held: BTreeMap<SortieId, IndexedSortie> = held
        .into_iter()
        .map(|sortie| (sortie.row.key.sortie.clone(), sortie))
        .collect();
    let listed = offered
        .map(|offered| offered.sorties.as_slice())
        .unwrap_or_default();
    let mut rows: Vec<VehicleSortie> = listed
        .iter()
        .map(|offer| on_vehicle(offer, held.remove(&offer.sortie).as_ref()))
        .collect();
    let known = offered.is_some();
    rows.extend(held.into_values().map(|sortie| held_only(sortie, known)));
    rows
}

fn on_vehicle(offer: &OfferedSortie, held: Option<&IndexedSortie>) -> VehicleSortie {
    let download_state = match held {
        None => DownloadState::VehicleOnly,
        Some(held) if offer.generation > held.row.generation => {
            DownloadState::NewerGenerationAvailable
        }
        Some(held) => holding_state(held.row.holding),
    };
    let held_pairs: HashSet<(&str, &str)> = held
        .iter()
        .flat_map(|held| &held.files)
        .map(|file| (file.path.as_str(), file.sha256.as_str()))
        .collect();
    let changed_files = offer
        .files
        .iter()
        .filter(|file| !held_pairs.contains(&(file.path.as_str(), file.sha256.as_str())))
        .map(|file| file.path.clone())
        .collect();
    VehicleSortie {
        sortie_id: offer.sortie.to_string(),
        download_state,
        on_vehicle: Some(true),
        vehicle_generation: Some(offer.generation.get()),
        vehicle_state: Some(offer.state),
        held_generation: held.map(|held| held.row.generation.get()),
        archive: held.map(|held| held.row.archive),
        end: offer.end,
        armed_at_ms: offer.armed_at_ms,
        disarmed_at_ms: offer.disarmed_at_ms,
        files: offer.files.clone(),
        held_files: held_paths(held),
        changed_files,
        release_state: None,
    }
}

fn held_only(held: IndexedSortie, listing_known: bool) -> VehicleSortie {
    let row = &held.row;
    VehicleSortie {
        sortie_id: row.key.sortie.to_string(),
        download_state: holding_state(row.holding),
        on_vehicle: listing_known.then_some(false),
        vehicle_generation: None,
        vehicle_state: None,
        held_generation: Some(row.generation.get()),
        archive: Some(row.archive),
        end: row.end,
        armed_at_ms: row.armed_at_ms,
        disarmed_at_ms: row.disarmed_at_ms,
        held_files: held_paths(Some(&held)),
        changed_files: Vec::new(),
        files: held.files,
        release_state: None,
    }
}

fn holding_state(holding: Holding) -> DownloadState {
    match holding {
        Holding::All => DownloadState::Downloaded,
        Holding::Some => DownloadState::Partial,
    }
}

fn held_paths(held: Option<&IndexedSortie>) -> Vec<String> {
    held.iter()
        .flat_map(|held| &held.files)
        .map(|file| file.path.clone())
        .collect()
}

/// The vehicle's sorties: its companion's listing joined with the index. A companion that cannot
/// be read answers `200` with `reachable: false`, the reason, and the last listing read.
#[utoipa::path(get, path = "/vehicles/{sysid}/sorties",
    params(("sysid" = u8, Path)),
    responses(
        (status = 200, body = VehicleSorties),
        (status = 404, description = "unknown_vehicle or device_not_paired"),
    ))]
pub(crate) async fn vehicle_sorties(
    State(sorties): State<Sorties>,
    Path(sysid): Path<u8>,
) -> Result<Json<VehicleSorties>, RecordsError> {
    let sysid = Sysid::new(sysid).ok_or(RecordsError::UnknownVehicle)?;
    Ok(Json(sorties.of_vehicle(sysid).await?))
}
