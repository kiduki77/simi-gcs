//! One field GCS for the G6-20 field analysis tests: vehicle 3 flies world captures of nadir
//! photos over a site near Seoul, the real auto watcher retrieves the judgment files after each
//! landing, and the analyser runs over fake ports whose every call a test can read.
//!
//! Tests run on tokio's paused clock with auto-advance held off (`freeze`), so time moves only when
//! a test or the fake COLMAP moves it. The analyser's clock reads that paused clock, so the budget
//! and the 12 h waits move with it. A fake COLMAP step moves the clock by the time it "takes".
//!
//! Wiring only: a later change to how the analyser is built may change this file, never what a
//! fake records or answers.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use capture_quality::colmap::{CameraModel, RegisteredImage, SparseCamera, SparsePoint};
use capture_quality::{
    GroundModel, PREDICTOR_WIRE_VERSION, PredictorLevel, PredictorOutcome, PredictorRequest,
    PredictorResult, RegionError, RequestRegion, SparseModel,
};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, Clock, FleetSnapshot, Fresh,
    IdentityState, LinkEpoch, LinkId, LinkState, Priority as RoutePriority, RouteSummary, Stamp,
    Sysid, SystemClock, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_records::archive_io::{ContextPort, FlownPlanAnswer};
use ops_records::auto::{ArmedSignal, AutoParts, AutoRetrieval};
use ops_records::delete::{DeletionParts, Deletions};
use ops_records::field_analysis::{
    ChildSample, ColmapBuild, ColmapInstall, ColmapPin, FieldAnalyses, FieldAnalysis,
    FieldAnalysisBook, FieldAnalysisParts, FieldAnalysisSettings, FieldGround, FieldGroundAnswer,
    FieldPlan, FieldPlans, FieldState, GpuInfo, GpuVendor, LonLatBounds, Machine, MachineResources,
    PredictorRunner, PredictorStep, ReshootSink, SfmChild, SfmReadError, SfmRunner, SfmStartError,
    SfmStep, SfmSubcommand, SinkAnswer, StateHook, StepExit,
};
use ops_records::index::{Archive, DeviceId, EndReason, SortieFile, SortieId, SortieKey};
use ops_records::listing::{
    CompanionListing, CompanionSortiesPort, OfferState, OfferedSortie, OfferedSorties,
};
use ops_records::release::{CompanionReleasePort, ReleaseAnswer, ReleaseCallError};
use ops_records::retrieval::{
    CHUNK_BYTES, ChunkError, ChunkRequest, CompanionFilesPort, RetrievalBook, RetrievalParts,
    RetrievalState, RetrievalTrigger, Retrievals,
};
use record_api::archive::ArchivedCamera;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_geo::drone::{Geodetic, LocalNed};
use simi_geo::{LonLat, ValidPolygon};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tower::ServiceExt;
use world_api::CaptureTargets;
use world_api::reshoot::{ReshootBasis, ReshootCamera, ReshootExposure, ReshootRequest};

use crate::support::captures::{
    ARMED_FC, EPOCH_NS, Exif, Pose, S, SortieDir, gps_stamp, mapping_camera,
};
use crate::support::{ARMED_AT, DEVICE, DISARMED_AT};

pub const PREFIX: &str = "/api/ops/v1";
pub const SYSID: u8 = 3;
pub const HOUR_MS: i64 = 60 * 60 * 1000;
/// Sea level of the flat ground under the site, metres.
pub const GROUND_AMSL_M: f64 = 30.0;
pub const AGL_M: f64 = 50.0;
/// The site, metres east and north of its south-west corner.
pub const SITE_W: f64 = 120.0;
pub const SITE_H: f64 = 100.0;
/// The south-west corner of the site.
pub const ORIGIN: (f64, f64) = (37.5, 127.0);
/// Photos the survey takes over the site: three lines north, 15 photos each, the east line
/// leaving out 40 m to 80 m north.
pub const SITE_PHOTOS: usize = 40;
/// Photos taken 1 km north of the site, on the way back. They see no cell of it.
pub const FAR_PHOTOS: usize = 60;
pub const PHOTOS: usize = SITE_PHOTOS + FAR_PHOTOS;
/// The probe takes this many photos, or every photo when there are fewer.
pub const PROBE_PHOTOS: usize = 20;

pub fn sec(s: u64) -> Duration {
    Duration::from_secs(s)
}

pub fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `(lat, lon)` of the point `x` metres east and `y` metres north of the site's corner.
pub fn local(x: f64, y: f64) -> (f64, f64) {
    let lat = ORIGIN.0 + y / 111_320.0;
    let lon = ORIGIN.1 + x / (111_320.0 * ORIGIN.0.to_radians().cos());
    (lat, lon)
}

fn lonlat(x: f64, y: f64) -> LonLat {
    let (lat, lon) = local(x, y);
    LonLat { lon, lat }
}

pub fn site() -> ValidPolygon {
    ValidPolygon::from_ring(vec![
        lonlat(0.0, 0.0),
        lonlat(SITE_W, 0.0),
        lonlat(SITE_W, SITE_H),
        lonlat(0.0, SITE_H),
    ])
    .expect("the site is a valid polygon")
}

/// The ground under the site above the ellipsoid.
pub fn ground_h_m() -> f64 {
    let n = ops_records::capture_join::geoid_undulation_m(ORIGIN.0, ORIGIN.1)
        .expect("Seoul is inside the geoid grid");
    GROUND_AMSL_M + n
}

pub fn basis() -> ReshootBasis {
    ReshootBasis {
        camera: ReshootCamera {
            label: "test__mapper".to_owned(),
            sensor_width_mm: 13.2,
            sensor_height_mm: 8.8,
            focal_length_mm: 8.8,
            image_width_px: 5472,
            image_height_px: 3648,
        },
        exposure: ReshootExposure {
            shutter_max_s: 0.002,
            iso_max: 800,
        },
        targets: CaptureTargets {
            gsd_m_per_px: 0.02,
            front_overlap: 0.8,
            side_overlap: 0.6,
            min_views: 3,
            stereo_angle_deg: (8.0, 60.0),
        },
    }
}

/// One photo of the survey.
#[derive(Debug, Clone)]
pub struct Photo {
    pub path: String,
    pub seq: u32,
    pub fc: u64,
    pub x: f64,
    pub y: f64,
}

/// The first `count` photos of the survey, in shutter order: [`SITE_PHOTOS`] over the site, then
/// [`FAR_PHOTOS`] far north of it.
pub fn survey(count: usize) -> Vec<Photo> {
    let mut places = Vec::new();
    for line_x in [0.0, 50.0, 100.0] {
        for n in 0..15 {
            let y = -20.0 + f64::from(n) * 10.0;
            if line_x == 100.0 && (40.0..=80.0).contains(&y) {
                continue;
            }
            places.push((line_x, y));
        }
    }
    for n in 0..FAR_PHOTOS {
        places.push((
            f64::from(n as u32 % 10) * 10.0,
            1000.0 + f64::from(n as u32 / 10) * 10.0,
        ));
    }
    assert_eq!(places.len(), PHOTOS);
    places
        .into_iter()
        .take(count)
        .enumerate()
        .map(|(i, (x, y))| Photo {
            path: format!("photos/{:04}.jpg", i + 1),
            seq: i as u32 + 1,
            fc: ARMED_FC + 5 * S + i as u64 * 5 * S,
            x,
            y,
        })
        .collect()
}

/// One sortie the vehicle lists: its files and when it flew.
#[derive(Debug, Clone)]
pub struct Flight {
    pub sortie: String,
    pub generation: u64,
    pub armed_at_ms: i64,
    pub disarmed_at_ms: i64,
    pub photos: Vec<Photo>,
    pub files: BTreeMap<String, (String, Vec<u8>)>,
}

impl Flight {
    /// The world capture sortie `sortie` with `photos`, flown `shift_h` hours after the first.
    pub fn world(sortie: &str, shift_h: i64, photos: Vec<Photo>) -> Flight {
        let shift_ns = shift_h * HOUR_MS * 1_000_000;
        let epoch = EPOCH_NS + shift_ns;
        let mut dir = SortieDir::new(Some(epoch), ARMED_FC, ARMED_FC + 600 * S);
        for photo in &photos {
            let (lat, lon) = local(photo.x, photo.y);
            let pose = Pose {
                lat,
                lon,
                alt_amsl_m: GROUND_AMSL_M + AGL_M,
                alt_rel_m: AGL_M,
                ..Pose::good()
            };
            dir.bracket(photo.fc, &pose);
            dir.shot(
                photo.fc,
                photo.seq,
                gps_stamp(epoch + photo.fc as i64, Some(1_000_000)),
                &photo.path,
                &Exif::exposure_only(),
            );
        }
        Flight {
            sortie: sortie.to_owned(),
            generation: 1,
            armed_at_ms: ARMED_AT + shift_h * HOUR_MS,
            disarmed_at_ms: DISARMED_AT + shift_h * HOUR_MS,
            photos,
            files: dir.contents(),
        }
    }

    /// The same flight with no `capture` file.
    pub fn without_photos(mut self) -> Flight {
        self.files.retain(|_, (role, _)| role != "capture");
        self.photos.clear();
        self
    }

    pub fn key(&self) -> SortieKey {
        SortieKey {
            device: DeviceId::parse(DEVICE).unwrap(),
            sortie: SortieId::parse(&self.sortie).unwrap(),
        }
    }

    pub fn listed(&self) -> Vec<SortieFile> {
        self.files
            .iter()
            .map(|(path, (role, bytes))| SortieFile {
                path: path.clone(),
                role: role.clone(),
                sha256: sha_hex(bytes),
                bytes: bytes.len() as u64,
            })
            .collect()
    }

    pub fn paths_of(&self, roles: &[&str]) -> Vec<String> {
        self.files
            .iter()
            .filter(|(_, (role, _))| roles.contains(&role.as_str()))
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub fn capture_paths(&self) -> Vec<String> {
        self.paths_of(&["capture"])
    }

    /// The image name COLMAP is given for `path`.
    pub fn image(&self, path: &str) -> String {
        format!("{DEVICE}/{}/{}/{path}", self.sortie, self.generation)
    }

    pub fn images(&self) -> Vec<String> {
        self.photos
            .iter()
            .map(|photo| self.image(&photo.path))
            .collect()
    }

    pub fn plan_key(&self) -> (u8, i64, i64) {
        (SYSID, self.armed_at_ms, self.disarmed_at_ms)
    }
}

pub fn capture_plan(digest: &str) -> FieldPlan {
    FieldPlan::Capture(Box::new(ops_records::field_analysis::CapturePlan {
        upload_id: 41,
        intent_digest: digest.to_owned(),
        site: site(),
        basis: basis(),
        sortie_of: None,
        reshoot: false,
        reshoot_round: None,
    }))
}

// ---------------------------------------------------------------------------------------------
// The vehicle side.

/// How the core last saw one vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Disarmed,
    Armed,
    /// Never observed: `armed_unknown`.
    Unknown,
    /// Disarmed 10 s ago: `stale`.
    Stale,
    /// Disarmed, its link lost: `link_lost`.
    LinkLost,
}

/// The fleet as the vehicle actors publish it. Every read stamps each sample with the time of the
/// read, as the actors keep publishing, without waking anyone; `set` publishes and wakes.
pub struct FieldFleet {
    seen: Mutex<BTreeMap<u8, (Seen, LinkEpoch)>>,
    published: watch::Sender<FleetSnapshot>,
}

impl FieldFleet {
    fn new() -> Arc<FieldFleet> {
        let seen = BTreeMap::from([(SYSID, (Seen::Disarmed, LinkEpoch::fresh()))]);
        Arc::new(FieldFleet {
            published: watch::channel(snapshot_of(&seen)).0,
            seen: Mutex::new(seen),
        })
    }

    pub fn set(&self, sysid: u8, seen: Seen) {
        let mut all = self.seen.lock().unwrap();
        let epoch = all
            .get(&sysid)
            .map_or_else(LinkEpoch::fresh, |(_, epoch)| *epoch);
        all.insert(sysid, (seen, epoch));
        self.published.send_replace(snapshot_of(&all));
    }

    pub fn forget(&self, sysid: u8) {
        let mut all = self.seen.lock().unwrap();
        all.remove(&sysid);
        self.published.send_replace(snapshot_of(&all));
    }

    fn restamp(&self) {
        let all = self.seen.lock().unwrap();
        let snapshot = snapshot_of(&all);
        self.published.send_if_modified(|published| {
            *published = snapshot;
            false
        });
    }
}

fn snapshot_of(all: &BTreeMap<u8, (Seen, LinkEpoch)>) -> FleetSnapshot {
    let now = Stamp::now();
    let route = RouteSummary {
        link: LinkId::new(1),
        autopilot_component: 1,
        priority: RoutePriority(10),
        signed: false,
    };
    let ago = Stamp {
        wall: now.wall - sec(10),
        mono: now.mono.checked_sub(sec(10)).unwrap(),
    };
    let fleet = all
        .iter()
        .map(|(&id, &(seen, epoch))| {
            let sysid = Sysid::new(id).unwrap();
            let link = match seen {
                Seen::LinkLost => LinkState::Lost {
                    since: ago,
                    last_route: route,
                },
                _ => LinkState::Alive {
                    route,
                    last_heartbeat: now,
                },
            };
            let mut snapshot = VehicleSnapshot::unobserved(
                sysid,
                VehicleOrigin::Real,
                link,
                IdentityState::Ok,
                Availabilities::from_fn(|_| Availability::Allowed),
                now,
            );
            snapshot.armed = match seen {
                Seen::Disarmed | Seen::LinkLost => {
                    Fresh::observed((Armed::Disarmed, ArmedBasis::Telemetry), now)
                }
                Seen::Armed => Fresh::observed((Armed::Armed, ArmedBasis::Telemetry), now),
                Seen::Unknown => Fresh::unknown(),
                Seen::Stale => Fresh::observed((Armed::Disarmed, ArmedBasis::Telemetry), ago),
            };
            snapshot.link_epoch = epoch;
            (sysid, Arc::new(snapshot))
        })
        .collect();
    Arc::new(fleet)
}

impl VehicleStates for FieldFleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.restamp();
        self.published.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.restamp();
        self.published.subscribe()
    }
}

/// Vehicle 3's companion. It lists `flights`, serves their bytes, and records every chunk asked.
/// A `capture` fetch first takes a permit when `pace_photos` is set, and fails with `fault` when
/// one is set.
#[derive(Clone, Default)]
pub struct FieldCompanion {
    pub flights: Arc<Mutex<Vec<Flight>>>,
    pub lists: Arc<Mutex<usize>>,
    pub fetched: Arc<Mutex<Vec<(String, String)>>>,
    pub photo_gate: Arc<Mutex<Option<Arc<Semaphore>>>>,
    pub fault: Arc<Mutex<Option<ChunkError>>>,
    /// Listed sizes no volume can hold, by path.
    pub huge: Arc<Mutex<HashSet<String>>>,
}

impl FieldCompanion {
    pub fn offer(&self, flight: &Flight) {
        let mut flights = self.flights.lock().unwrap();
        flights.retain(|listed| listed.sortie != flight.sortie);
        flights.push(flight.clone());
    }

    pub fn withdraw(&self, sortie: &str) {
        self.flights
            .lock()
            .unwrap()
            .retain(|listed| listed.sortie != sortie);
    }

    pub fn pace_photos(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.photo_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    /// Every path fetched of `sortie`, once each, in first-fetch order.
    pub fn fetched_of(&self, sortie: &str) -> Vec<String> {
        let mut seen = HashSet::new();
        self.fetched
            .lock()
            .unwrap()
            .iter()
            .filter(|(of, _)| of == sortie)
            .filter(|(_, path)| seen.insert(path.clone()))
            .map(|(_, path)| path.clone())
            .collect()
    }

    /// How many chunks of `path` were asked.
    pub fn fetches_of(&self, sortie: &str, path: &str) -> usize {
        self.fetched
            .lock()
            .unwrap()
            .iter()
            .filter(|(of, p)| of == sortie && p == path)
            .count()
    }
}

impl CompanionSortiesPort for FieldCompanion {
    fn list(&self, sysid: Sysid) -> BoxFuture<'_, CompanionListing> {
        *self.lists.lock().unwrap() += 1;
        let flights = self.flights.lock().unwrap().clone();
        let huge = self.huge.lock().unwrap().clone();
        Box::pin(async move {
            if sysid.get() != SYSID {
                return CompanionListing::NotPaired;
            }
            let sorties = flights
                .iter()
                .map(|flight| OfferedSortie {
                    sortie: SortieId::parse(&flight.sortie).unwrap(),
                    generation: NonZeroU64::new(flight.generation).unwrap(),
                    state: OfferState::Complete,
                    end: EndReason::Disarm,
                    armed_at_ms: Some(flight.armed_at_ms),
                    disarmed_at_ms: Some(flight.disarmed_at_ms),
                    files: flight
                        .listed()
                        .into_iter()
                        .map(|mut file| {
                            if huge.contains(&file.path) {
                                file.bytes = 1 << 60;
                            }
                            file
                        })
                        .collect(),
                })
                .collect();
            CompanionListing::Paired {
                device: DeviceId::parse(DEVICE).unwrap(),
                listing: Ok(OfferedSorties {
                    sorties,
                    rejected: Vec::new(),
                }),
            }
        })
    }
}

impl CompanionFilesPort for FieldCompanion {
    fn fetch(&self, _: Sysid, chunk: ChunkRequest) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
        Box::pin(async move {
            let flights = self.flights.lock().unwrap().clone();
            let file = flights
                .iter()
                .filter(|flight| flight.sortie == chunk.sortie.as_str())
                .find_map(|flight| flight.files.get(&chunk.path).cloned());
            let Some((role, bytes)) = file else {
                return Err(ChunkError::SortieChanged);
            };
            if role == "capture" {
                let gate = self.photo_gate.lock().unwrap().clone();
                if let Some(gate) = gate {
                    gate.acquire().await.unwrap().forget();
                }
                let fault = *self.fault.lock().unwrap();
                if let Some(fault) = fault {
                    return Err(fault);
                }
            }
            if sha_hex(&bytes) != chunk.sha256 {
                return Err(ChunkError::SortieChanged);
            }
            self.fetched
                .lock()
                .unwrap()
                .push((chunk.sortie.as_str().to_owned(), chunk.path.clone()));
            let start = usize::try_from(chunk.offset).unwrap().min(bytes.len());
            let end = (start + usize::try_from(chunk.len).unwrap()).min(bytes.len());
            Ok(bytes[start..end].to_vec())
        })
    }
}

impl CompanionReleasePort for FieldCompanion {
    fn paired_sysid(&self, _: &DeviceId) -> Option<Sysid> {
        Sysid::new(SYSID)
    }

    fn release(
        &self,
        _: Sysid,
        _: &DeviceId,
        _: &SortieId,
        _: NonZeroU64,
    ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
        Box::pin(std::future::pending())
    }
}

/// The mounted mapping camera.
pub struct Cameras;

impl ContextPort for Cameras {
    fn cameras(&self, _: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>> {
        Box::pin(async { Some(vec![mapping_camera()]) })
    }

    fn flown_plan(&self, _: Sysid, _: i64, _: i64) -> BoxFuture<'_, FlownPlanAnswer> {
        Box::pin(async { FlownPlanAnswer::Unavailable })
    }
}

// ---------------------------------------------------------------------------------------------
// The analyser's ports.

/// The flown plan of each window, and every window asked.
#[derive(Default)]
pub struct Plans {
    pub plans: Mutex<HashMap<(u8, i64, i64), FieldPlan>>,
    pub asked: Mutex<Vec<(u8, i64, i64)>>,
}

impl Plans {
    pub fn set(&self, flight: &Flight, plan: FieldPlan) {
        self.plans.lock().unwrap().insert(flight.plan_key(), plan);
    }

    pub fn asked_for(&self, flight: &Flight) -> bool {
        self.asked.lock().unwrap().contains(&flight.plan_key())
    }
}

impl FieldPlans for Plans {
    fn of_sortie(&self, sysid: Sysid, armed: i64, disarmed: i64) -> BoxFuture<'_, FieldPlan> {
        let window = (sysid.get(), armed, disarmed);
        self.asked.lock().unwrap().push(window);
        let plan = self
            .plans
            .lock()
            .unwrap()
            .get(&window)
            .cloned()
            .unwrap_or(FieldPlan::Unknown);
        Box::pin(async move { plan })
    }
}

/// Flat ground everywhere.
pub struct Flat;

impl GroundModel for Flat {
    fn height_ellipsoid_m(&self, _: LonLat) -> Option<f64> {
        Some(ground_h_m())
    }
}

pub struct Ground;

impl FieldGround for Ground {
    fn over(&self, _: LonLatBounds) -> BoxFuture<'_, FieldGroundAnswer> {
        Box::pin(async {
            FieldGroundAnswer {
                ground: Arc::new(Flat),
                partial: false,
            }
        })
    }
}

/// 8 cores, 32 GiB, and the GPU a test gives it. Every sample reads 1 GiB of RAM and, unless the
/// driver is WDDM, 2 GiB of VRAM. The GPU has [`FREE_VRAM`] free unless a test sets `free_vram`.
pub struct FakeMachine {
    pub gpu: Mutex<Option<GpuInfo>>,
    pub wddm: AtomicBool,
    pub sampled: Mutex<Vec<u32>>,
    pub free_vram: Mutex<Option<u64>>,
}

/// Enough for the first rung of [`PREDICTOR_LEVELS`].
pub const FREE_VRAM: u64 = 7 << 30;

pub const CORES: u32 = 8;
pub const RAM: u64 = 32 << 30;
pub const SAMPLE_RSS: u64 = 1 << 30;
pub const SAMPLE_VRAM: u64 = 2 << 30;

pub fn rtx(vram_gib: u64) -> GpuInfo {
    GpuInfo {
        name: "NVIDIA GeForce RTX 4060 Laptop GPU".to_owned(),
        vendor: GpuVendor::Nvidia,
        vram_bytes: vram_gib << 30,
    }
}

impl Machine for FakeMachine {
    fn resources(&self) -> MachineResources {
        MachineResources {
            cores: CORES,
            ram_bytes: RAM,
            gpu: self.gpu.lock().unwrap().clone(),
        }
    }

    fn sample(&self, pid: u32) -> ChildSample {
        self.sampled.lock().unwrap().push(pid);
        ChildSample {
            rss_bytes: SAMPLE_RSS,
            vram_used_bytes: (!self.wddm.load(Ordering::SeqCst)).then_some(SAMPLE_VRAM),
        }
    }

    fn free_vram(&self) -> Option<u64> {
        *self.free_vram.lock().unwrap()
    }
}

/// Reshoot intake: every request submitted, in order, answered from `answers` or `Received`.
/// While `hold` is set, a submit waits for it to be cleared.
#[derive(Default)]
pub struct FakeSink {
    pub submitted: Mutex<Vec<ReshootRequest>>,
    pub answers: Mutex<Vec<SinkAnswer>>,
    pub held: Mutex<Option<Arc<Notify>>>,
    pub calls: watch::Sender<usize>,
}

impl FakeSink {
    pub fn hold(&self) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        *self.held.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    pub fn requests(&self) -> Vec<ReshootRequest> {
        self.submitted.lock().unwrap().clone()
    }

    pub async fn until_submitted(&self, count: usize) {
        self.calls
            .subscribe()
            .wait_for(|calls| *calls >= count)
            .await
            .unwrap();
    }
}

impl ReshootSink for FakeSink {
    fn submit(&self, request: ReshootRequest) -> BoxFuture<'_, SinkAnswer> {
        self.submitted.lock().unwrap().push(request);
        self.calls.send_modify(|calls| *calls += 1);
        let held = self.held.lock().unwrap().clone();
        let answer = {
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() {
                SinkAnswer::Received
            } else {
                answers.remove(0)
            }
        };
        Box::pin(async move {
            if let Some(gate) = held {
                gate.notified().await;
            }
            answer
        })
    }
}

/// The fake helper's ladder: 518, 392 and 266 px needing 6, 4 and 2 GiB, with no time per photo
/// so that the predictor reserves nothing of the budget unless a test says so.
pub static PREDICTOR_LEVELS: [PredictorLevel; 3] = [
    PredictorLevel {
        long_edge_px: 518,
        views_per_chunk: 16,
        vram_bytes: 6 << 30,
        s_per_photo: 0.0,
    },
    PredictorLevel {
        long_edge_px: 392,
        views_per_chunk: 16,
        vram_bytes: 4 << 30,
        s_per_photo: 0.0,
    },
    PredictorLevel {
        long_edge_px: 266,
        views_per_chunk: 16,
        vram_bytes: 2 << 30,
        s_per_photo: 0.0,
    },
];

/// The peak VRAM a scoring outcome of the fake reports.
pub const PREDICTOR_PEAK_VRAM: u64 = 3 << 30;

/// What one run writes to `outcome.json`, from the request it was given; `None` writes nothing.
pub type OutcomeBytes = Arc<dyn Fn(&PredictorRequest) -> Option<Vec<u8>> + Send + Sync>;

/// How one start of the fake helper ends.
#[derive(Clone)]
pub struct PredictorEnd {
    pub start_fails: bool,
    /// Runs until killed or `release_held`.
    pub hold: bool,
    /// The time the run takes on the paused clock. Past the step's wall time it ends `TimedOut`
    /// having written nothing.
    pub time: Duration,
    /// `None` exits as the helper does: 0 when it wrote `ok`, 1 otherwise.
    pub exit: Option<StepExit>,
    pub writes: OutcomeBytes,
}

/// `{version: 1, attempt: <the request's>, result}`.
pub fn outcome_for(request: &PredictorRequest, result: PredictorResult) -> PredictorOutcome {
    PredictorOutcome {
        version: PREDICTOR_WIRE_VERSION,
        attempt: request.attempt,
        result,
    }
}

impl PredictorEnd {
    /// Writes `outcome` of the request and exits as the helper does: 0 for `ok`, else 1.
    pub fn outcome(
        outcome: impl Fn(&PredictorRequest) -> PredictorOutcome + Send + Sync + 'static,
    ) -> PredictorEnd {
        PredictorEnd {
            start_fails: false,
            hold: false,
            time: Duration::ZERO,
            exit: None,
            writes: Arc::new(move |request| Some(serde_json::to_vec(&outcome(request)).unwrap())),
        }
    }

    /// Writes `result` for the request, at its attempt.
    pub fn result(result: PredictorResult) -> PredictorEnd {
        PredictorEnd::outcome(move |request| outcome_for(request, result.clone()))
    }

    /// `ok` at the request's level, each region's raw error from `error(index, region)`.
    pub fn scores(
        error: impl Fn(usize, &RequestRegion) -> Option<f64> + Send + Sync + 'static,
    ) -> PredictorEnd {
        PredictorEnd::outcome(move |request| {
            outcome_for(
                request,
                PredictorResult::Ok {
                    level: request.level,
                    regions: request
                        .regions
                        .iter()
                        .enumerate()
                        .map(|(n, region)| RegionError {
                            id: region.id,
                            error: error(n, region),
                        })
                        .collect(),
                    peak_vram_bytes: Some(PREDICTOR_PEAK_VRAM),
                },
            )
        })
    }

    /// `ok` with every region `null`: what the fake answers when a test scripted nothing.
    pub fn all_null() -> PredictorEnd {
        PredictorEnd::scores(|_, _| None)
    }

    /// Writes `bytes` as they are and exits with `exit`.
    pub fn raw(bytes: &[u8], exit: StepExit) -> PredictorEnd {
        let bytes = bytes.to_vec();
        PredictorEnd {
            start_fails: false,
            hold: false,
            time: Duration::ZERO,
            exit: Some(exit),
            writes: Arc::new(move |_| Some(bytes.clone())),
        }
    }

    /// Exits with `exit` having written nothing.
    pub fn silent(exit: StepExit) -> PredictorEnd {
        PredictorEnd {
            start_fails: false,
            hold: false,
            time: Duration::ZERO,
            exit: Some(exit),
            writes: Arc::new(|_| None),
        }
    }

    /// The helper cannot be started.
    pub fn start_failure() -> PredictorEnd {
        PredictorEnd {
            start_fails: true,
            ..PredictorEnd::silent(StepExit::Success)
        }
    }

    pub fn held(mut self) -> PredictorEnd {
        self.hold = true;
        self
    }

    pub fn taking(mut self, time: Duration) -> PredictorEnd {
        self.time = time;
        self
    }
}

/// One start of the helper, as the fake saw it.
#[derive(Debug, Clone)]
pub struct PredictorCall {
    pub step: PredictorStep,
    /// Whether `<dir>/outcome.json` existed when the step started.
    pub stale_outcome: bool,
    pub start_failed: bool,
    pub killed: Arc<AtomicBool>,
    /// Whether the path in [`FakePredictorRunner::watch`] existed when the run was killed.
    pub watched_at_kill: Arc<Mutex<Option<bool>>>,
    pub exit: Arc<Mutex<Option<StepExit>>>,
}

/// The predictor helper: each start records its step and ends as the next scripted
/// [`PredictorEnd`], or as [`PredictorEnd::all_null`] when none is left. `outcome` reads and
/// parses `<dir>/outcome.json` as the product's runner does, without its byte cap.
pub struct FakePredictorRunner {
    pub levels: Mutex<&'static [PredictorLevel]>,
    pub ends: Mutex<VecDeque<PredictorEnd>>,
    /// Every start asked for, failed ones included.
    pub calls: Mutex<usize>,
    pub steps: Mutex<Vec<PredictorCall>>,
    pub started: watch::Sender<usize>,
    pub watch: Mutex<Option<PathBuf>>,
    held: Mutex<Vec<watch::Sender<bool>>>,
}

impl Default for FakePredictorRunner {
    fn default() -> Self {
        FakePredictorRunner {
            levels: Mutex::new(&PREDICTOR_LEVELS),
            ends: Mutex::default(),
            calls: Mutex::default(),
            steps: Mutex::default(),
            started: watch::channel(0).0,
            watch: Mutex::default(),
            held: Mutex::default(),
        }
    }
}

impl FakePredictorRunner {
    /// The ends of the next starts, in order.
    pub fn script(&self, ends: impl IntoIterator<Item = PredictorEnd>) {
        self.ends.lock().unwrap().extend(ends);
    }

    pub fn set_levels(&self, levels: Vec<PredictorLevel>) {
        *self.levels.lock().unwrap() = Box::leak(levels.into_boxed_slice());
    }

    pub fn calls(&self) -> Vec<PredictorCall> {
        self.steps.lock().unwrap().clone()
    }

    pub fn starts(&self) -> usize {
        *self.calls.lock().unwrap()
    }

    /// Waits for the `count`-th start, and returns it.
    pub async fn until_started(&self, count: usize) -> PredictorCall {
        self.started
            .subscribe()
            .wait_for(|started| *started >= count)
            .await
            .unwrap();
        self.calls()[count - 1].clone()
    }

    /// Lets every held run end.
    pub fn release_held(&self) {
        for held in self.held.lock().unwrap().drain(..) {
            let _ = held.send(true);
        }
    }
}

struct FakePredictorChild {
    call: PredictorCall,
    end: PredictorEnd,
    held: Option<watch::Receiver<bool>>,
    watch: Option<PathBuf>,
}

impl SfmChild for FakePredictorChild {
    fn id(&self) -> Option<u32> {
        Some(4343)
    }

    fn wait(&mut self) -> BoxFuture<'_, StepExit> {
        Box::pin(async move {
            if let Some(held) = &mut self.held {
                let _ = held.wait_for(|released| *released).await;
            }
            let step = &self.call.step;
            let exit = match step.limits.wall_time {
                Some(limit) if self.end.time > limit => {
                    tokio::time::advance(limit).await;
                    StepExit::TimedOut
                }
                _ => {
                    tokio::time::advance(self.end.time).await;
                    let written = (self.end.writes)(&step.request);
                    if let Some(bytes) = &written {
                        std::fs::create_dir_all(&step.dir).unwrap();
                        std::fs::write(step.dir.join("outcome.json"), bytes).unwrap();
                    }
                    self.end.exit.unwrap_or_else(|| {
                        let ok = written
                            .and_then(|bytes| {
                                serde_json::from_slice::<PredictorOutcome>(&bytes).ok()
                            })
                            .is_some_and(|outcome| {
                                matches!(outcome.result, PredictorResult::Ok { .. })
                            });
                        if ok {
                            StepExit::Success
                        } else {
                            StepExit::Failed { code: Some(1) }
                        }
                    })
                }
            };
            *self.call.exit.lock().unwrap() = Some(exit);
            exit
        })
    }

    fn kill(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            *self.call.watched_at_kill.lock().unwrap() = self.watch.as_ref().map(|p| p.exists());
            self.call.killed.store(true, Ordering::SeqCst);
        })
    }
}

impl PredictorRunner for FakePredictorRunner {
    fn levels(&self) -> &[PredictorLevel] {
        *self.levels.lock().unwrap()
    }

    fn start(&self, step: PredictorStep) -> Result<Box<dyn SfmChild>, SfmStartError> {
        *self.calls.lock().unwrap() += 1;
        let end = self
            .ends
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(PredictorEnd::all_null);
        let call = PredictorCall {
            stale_outcome: step.dir.join("outcome.json").exists(),
            start_failed: end.start_fails,
            killed: Arc::default(),
            watched_at_kill: Arc::default(),
            exit: Arc::default(),
            step,
        };
        self.steps.lock().unwrap().push(call.clone());
        self.started.send_modify(|started| *started += 1);
        if end.start_fails {
            return Err(SfmStartError::NotAllowed);
        }
        let held = end.hold.then(|| {
            let (release, held) = watch::channel(false);
            self.held.lock().unwrap().push(release);
            held
        });
        Ok(Box::new(FakePredictorChild {
            call,
            end,
            held,
            watch: self.watch.lock().unwrap().clone(),
        }))
    }

    fn outcome(&self, dir: &Path) -> Result<PredictorOutcome, SfmReadError> {
        match std::fs::read(dir.join("outcome.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| SfmReadError::Corrupt(error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(SfmReadError::Missing)
            }
            Err(error) => Err(SfmReadError::Corrupt(error.to_string())),
        }
    }
}

/// How the fake COLMAP answers.
#[derive(Debug, Clone)]
pub struct Script {
    /// Feature extraction time per photo given.
    pub extract_per_photo: Duration,
    pub match_time: Duration,
    pub map_time: Duration,
    /// Steps that run until killed or `release`d.
    pub hold: HashSet<SfmSubcommand>,
    /// How a step ends instead of `Success`.
    pub exits: HashMap<(SfmSubcommand, ColmapBuild), StepExit>,
    /// The mapper's model leaves these names out; `None` makes the model empty.
    pub unregistered: Option<HashSet<String>>,
}

impl Default for Script {
    fn default() -> Self {
        Script {
            extract_per_photo: Duration::from_millis(500),
            match_time: sec(5),
            map_time: sec(10),
            hold: HashSet::new(),
            exits: HashMap::new(),
            unregistered: Some(HashSet::new()),
        }
    }
}

/// One step a run started, as the fake saw it.
#[derive(Debug, Clone)]
pub struct StepCall {
    pub step: SfmStep,
    /// `project.ini` when the step started.
    pub ini: String,
    pub killed: Arc<AtomicBool>,
    pub ended: Arc<AtomicBool>,
    /// Whether the archive directory of its first photo still existed when it was killed.
    pub dir_at_kill: Arc<Mutex<Option<bool>>>,
    pub exit: Arc<Mutex<Option<StepExit>>>,
}

/// COLMAP: each step records what it was given, moves the paused clock by the time it takes and
/// ends as the script says. A held step keeps its first photo open until it is killed or
/// released, as COLMAP holds the file it reads.
pub struct FakeRunner {
    pub script: Mutex<Script>,
    pub calls: Mutex<Vec<StepCall>>,
    pub started: watch::Sender<usize>,
    pub release: Arc<Notify>,
    archive: PathBuf,
    poses: Mutex<HashMap<String, (f64, f64)>>,
}

impl FakeRunner {
    pub fn calls(&self) -> Vec<StepCall> {
        self.calls.lock().unwrap().clone()
    }

    pub fn of(&self, subcommand: SfmSubcommand) -> Vec<StepCall> {
        self.calls()
            .into_iter()
            .filter(|call| call.step.subcommand == subcommand)
            .collect()
    }

    /// Waits for the `count`-th step to start, and returns it.
    pub async fn until_started(&self, count: usize) -> StepCall {
        self.started
            .subscribe()
            .wait_for(|started| *started >= count)
            .await
            .unwrap();
        self.calls()[count - 1].clone()
    }

    /// Waits for the `nth` step of `subcommand` to start, from 1, and returns it.
    pub async fn until_step(&self, subcommand: SfmSubcommand, nth: usize) -> StepCall {
        self.started
            .subscribe()
            .wait_for(|_| self.of(subcommand).len() >= nth)
            .await
            .unwrap();
        self.of(subcommand)[nth - 1].clone()
    }

    pub fn script(&self, change: impl FnOnce(&mut Script)) {
        change(&mut self.script.lock().unwrap());
    }

    /// Lets every held step end.
    pub fn release_held(&self) {
        self.script.lock().unwrap().hold.clear();
        self.release.notify_waiters();
    }

    pub fn learn(&self, flight: &Flight) {
        let mut poses = self.poses.lock().unwrap();
        for photo in &flight.photos {
            poses.insert(flight.image(&photo.path), (photo.x, photo.y));
        }
    }

    fn model_of(&self, images: &[String], unregistered: &HashSet<String>) -> SparseModel {
        let poses = self.poses.lock().unwrap();
        let (lat0, lon0) = local(0.0, 0.0);
        let frame = LocalNed::new(Geodetic::new(lat0, lon0, ground_h_m()).unwrap());
        let (s, theta, shift) = (0.1, 30f64.to_radians(), [5.0, -3.0, 2.0]);
        let model = |ned: [f64; 3]| {
            let (sin, cos) = theta.sin_cos();
            [
                s * (cos * ned[0] - sin * ned[1]) + shift[0],
                s * (sin * ned[0] + cos * ned[1]) + shift[1],
                s * ned[2] + shift[2],
            ]
        };
        let mut registered = Vec::new();
        let mut centres = Vec::new();
        for (n, name) in images.iter().enumerate() {
            if unregistered.contains(name) {
                continue;
            }
            let Some(&(x, y)) = poses.get(name) else {
                continue;
            };
            let (lat, lon) = local(x, y);
            let ned = frame.to_ned(Geodetic::new(lat, lon, ground_h_m() + AGL_M).unwrap());
            let c = model(ned);
            let id = n as u32 + 1;
            registered.push(RegisteredImage {
                id,
                name: name.clone(),
                camera_id: 1,
                q: [1.0, 0.0, 0.0, 0.0],
                t: [-c[0], -c[1], -c[2]],
                observations: 0,
            });
            centres.push((id, x, y));
        }
        let mut points = Vec::new();
        let mut y = -10.0;
        while y <= SITE_H + 10.0 {
            let mut x = -10.0;
            while x <= SITE_W + 10.0 {
                let track: Vec<u32> = centres
                    .iter()
                    .filter(|(_, cx, cy)| (x - cx).abs() <= 30.0 && (y - cy).abs() <= 20.0)
                    .map(|(id, _, _)| *id)
                    .collect();
                if track.len() >= 2 {
                    let (lat, lon) = local(x, y);
                    let ned = frame.to_ned(Geodetic::new(lat, lon, ground_h_m()).unwrap());
                    points.push(SparsePoint {
                        id: points.len() as u64 + 1,
                        xyz: model(ned),
                        error_px: 0.4,
                        track,
                    });
                }
                x += 5.0;
            }
            y += 5.0;
        }
        SparseModel {
            cameras: vec![SparseCamera {
                id: 1,
                model: CameraModel::Pinhole,
                width: 5472,
                height: 3648,
                params: vec![3648.0, 3648.0, 2735.5, 1823.5],
            }],
            images: registered,
            points,
        }
    }

    /// Where the archive holds the photo COLMAP knows as `name`.
    fn archived(&self, name: &str) -> Option<PathBuf> {
        let parts: Vec<&str> = name.splitn(4, '/').collect();
        let [device, sortie, generation, path] = parts[..] else {
            return None;
        };
        let generation = NonZeroU64::new(generation.parse().ok()?)?;
        let key = SortieKey {
            device: DeviceId::parse(device)?,
            sortie: SortieId::parse(sortie)?,
        };
        Some(
            Archive::new(self.archive.clone())
                .generation_dir(&key, generation)
                .join(path),
        )
    }

    fn last_of(&self, work_dir: &Path, subcommand: SfmSubcommand) -> Option<StepCall> {
        self.calls()
            .into_iter()
            .rev()
            .find(|call| call.step.work_dir == work_dir && call.step.subcommand == subcommand)
    }
}

struct FakeChild {
    call: StepCall,
    held: bool,
    time: Duration,
    exit: StepExit,
    release: Arc<Notify>,
    open: Option<std::fs::File>,
    /// The archive directory of the step's first photo.
    first_dir: Option<PathBuf>,
}

impl SfmChild for FakeChild {
    fn id(&self) -> Option<u32> {
        Some(4242)
    }

    fn wait(&mut self) -> BoxFuture<'_, StepExit> {
        Box::pin(async move {
            if self.held {
                self.release.notified().await;
            }
            let limit = self.call.step.limits.wall_time;
            let exit = match limit {
                Some(limit) if self.time > limit => {
                    tokio::time::advance(limit).await;
                    StepExit::TimedOut
                }
                _ => {
                    tokio::time::advance(self.time).await;
                    self.exit
                }
            };
            self.open = None;
            *self.call.exit.lock().unwrap() = Some(exit);
            self.call.ended.store(true, Ordering::SeqCst);
            exit
        })
    }

    fn kill(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let dir_exists = self.first_dir.as_ref().map(|dir| dir.exists());
            *self.call.dir_at_kill.lock().unwrap() = dir_exists;
            self.call.killed.store(true, Ordering::SeqCst);
            self.open = None;
            self.call.ended.store(true, Ordering::SeqCst);
        })
    }
}

impl SfmRunner for FakeRunner {
    fn start(&self, step: SfmStep) -> Result<Box<dyn SfmChild>, SfmStartError> {
        let script = self.script.lock().unwrap().clone();
        let ini = std::fs::read_to_string(&step.project_ini).unwrap_or_default();
        let time = match step.subcommand {
            SfmSubcommand::FeatureExtractor => script.extract_per_photo * step.images.len() as u32,
            SfmSubcommand::SpatialMatcher => script.match_time,
            SfmSubcommand::GlobalMapper => script.map_time,
        };
        let held = script.hold.contains(&step.subcommand);
        let first = step.images.first().and_then(|name| self.archived(name));
        let open = match (&first, held) {
            (Some(path), true) => std::fs::File::open(path).ok(),
            _ => None,
        };
        let first_dir = first.and_then(|path| path.parent().map(Path::to_owned));
        let call = StepCall {
            exit: Arc::default(),
            ini,
            killed: Arc::default(),
            ended: Arc::default(),
            dir_at_kill: Arc::default(),
            step: step.clone(),
        };
        let exit = script
            .exits
            .get(&(step.subcommand, step.build))
            .copied()
            .unwrap_or(StepExit::Success);
        self.calls.lock().unwrap().push(call.clone());
        self.started.send_modify(|started| *started += 1);
        Ok(Box::new(FakeChild {
            call,
            held,
            time,
            exit,
            release: Arc::clone(&self.release),
            open,
            first_dir,
        }))
    }

    fn extracted(&self, work_dir: &Path) -> Result<u32, SfmReadError> {
        let call = self
            .last_of(work_dir, SfmSubcommand::FeatureExtractor)
            .ok_or(SfmReadError::Missing)?;
        let ok = *call.exit.lock().unwrap() == Some(StepExit::Success);
        Ok(if ok { call.step.images.len() as u32 } else { 0 })
    }

    fn model(&self, work_dir: &Path) -> Result<SparseModel, SfmReadError> {
        let call = self
            .last_of(work_dir, SfmSubcommand::GlobalMapper)
            .ok_or(SfmReadError::Missing)?;
        if *call.exit.lock().unwrap() != Some(StepExit::Success) {
            return Err(SfmReadError::Missing);
        }
        let unregistered = self.script.lock().unwrap().unregistered.clone();
        Ok(match unregistered {
            Some(unregistered) => self.model_of(&call.step.images, &unregistered),
            None => SparseModel {
                cameras: Vec::new(),
                images: Vec::new(),
                points: Vec::new(),
            },
        })
    }
}

/// The analyser's clock: a fixed start a minute after the first landing, moved by tokio's paused
/// clock.
pub struct PausedClock {
    wall: SystemTime,
    mono: std::time::Instant,
    tokio: tokio::time::Instant,
}

impl Clock for PausedClock {
    fn now(&self) -> Stamp {
        let moved = tokio::time::Instant::now() - self.tokio;
        Stamp {
            wall: self.wall + moved,
            mono: self.mono + moved,
        }
    }
}

/// `(reached, release)` of one hold.
type Gates = (Arc<Notify>, Arc<Notify>);

/// Holds the analysis when it reaches a state, until the test lets it go.
#[derive(Default)]
pub struct StateHolds {
    holds: Mutex<HashMap<FieldState, Gates>>,
}

impl StateHolds {
    /// The next time any analysis reaches `state` it waits; `reached` fires when it does.
    pub fn hold(&self, state: FieldState) -> Held {
        let reached = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        self.holds
            .lock()
            .unwrap()
            .insert(state, (Arc::clone(&reached), Arc::clone(&release)));
        Held { reached, release }
    }

    fn hook(self: &Arc<Self>) -> StateHook {
        let holds = Arc::clone(self);
        Arc::new(move |_, state| {
            let hold = holds.holds.lock().unwrap().remove(&state);
            Box::pin(async move {
                if let Some((reached, release)) = hold {
                    reached.notify_one();
                    release.notified().await;
                }
            })
        })
    }
}

pub struct Held {
    reached: Arc<Notify>,
    release: Arc<Notify>,
}

impl Held {
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    pub fn release(&self) {
        self.release.notify_one();
    }
}

/// The session every request carries, as the role a test sets.
#[derive(Clone)]
pub struct Session(Arc<Mutex<Role>>);

impl Authenticator for Session {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let role = *self.0.lock().unwrap();
        Box::pin(async move {
            Ok(Some(Actor::User {
                id: 7,
                username: "operator".to_owned(),
                role,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// Holds off tokio's auto-advance while it lives: a blocking task in flight does that.
pub struct Freeze {
    _thaw: std::sync::mpsc::Sender<()>,
}

pub fn freeze() -> Freeze {
    let (thaw, thawed) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || {
        let _ = thawed.recv();
    });
    Freeze { _thaw: thaw }
}

/// Lets every task that can run, run, including work another thread finishes in that time.
pub async fn settle() {
    let started = std::time::Instant::now();
    let mut turns = 0;
    while turns < 200 || started.elapsed() < Duration::from_millis(10) {
        tokio::task::yield_now().await;
        turns += 1;
    }
}

// ---------------------------------------------------------------------------------------------
// The GCS.

/// What stays across a restart.
pub struct Kept {
    pub dir: TempDir,
    pub store: Store,
    pub archive: Archive,
    pub fleet: Arc<FieldFleet>,
    pub companion: FieldCompanion,
    pub plans: Arc<Plans>,
    pub machine: Arc<FakeMachine>,
    pub sink: Arc<FakeSink>,
    pub runner: Arc<FakeRunner>,
    /// The COLMAP steps run on this instead of `runner` when set.
    pub sfm: Option<Arc<dyn SfmRunner>>,
    pub predictor: Arc<FakePredictorRunner>,
    /// Whether the analyser is given `predictor` at all: a GCS with no helper or models has none.
    pub predictor_installed: bool,
    pub settings: Arc<Mutex<FieldAnalysisSettings>>,
    pub registered: Arc<Mutex<Vec<u8>>>,
    pub colmap: ColmapInstall,
    pub holds: Arc<StateHolds>,
    pub clock: Arc<PausedClock>,
    pub freeze: Freeze,
}

pub struct Field {
    pub kept: Kept,
    pub router: Router,
    pub retrievals: Retrievals,
    pub deletions: Deletions,
    pub analyses: FieldAnalyses,
    pub role: Arc<Mutex<Role>>,
    auto: AutoRetrieval,
    signals: mpsc::Sender<ArmedSignal>,
}

/// The pinned builds under `<dir>/tools/colmap`.
fn install(dir: &Path) -> ColmapInstall {
    let write = |build: &str| {
        let path = dir.join("tools/colmap").join(build).join("bin/colmap.exe");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = format!("colmap {build} build").into_bytes();
        std::fs::write(&path, &bytes).unwrap();
        (path, sha_hex(&bytes))
    };
    let (cuda_executable, cuda_sha256) = write("cuda");
    let (cpu_executable, cpu_sha256) = write("cpu");
    ColmapInstall {
        cuda_executable,
        cpu_executable,
        pin: ColmapPin {
            version: ops_records::field_analysis::COLMAP_VERSION.to_owned(),
            cuda_sha256,
            cpu_sha256,
        },
    }
}

/// A field GCS with a GPU, the auto watcher on vehicle 3 on the ground, and nothing held.
pub async fn field() -> Field {
    field_with(Some(rtx(8))).await
}

pub async fn field_with(gpu: Option<GpuInfo>) -> Field {
    field_with_install(gpu, |_| {}).await
}

/// [`field_with`] whose COLMAP install `change` alters before the analyser opens.
pub async fn field_with_install(
    gpu: Option<GpuInfo>,
    change: impl FnOnce(&mut ColmapInstall),
) -> Field {
    field_built(gpu, change, None).await
}

/// [`field_with_install`] whose COLMAP steps run on `sfm`, a real COLMAP, instead of the fake.
pub async fn field_with_runner(
    gpu: Option<GpuInfo>,
    change: impl FnOnce(&mut ColmapInstall),
    sfm: Arc<dyn SfmRunner>,
) -> Field {
    field_built(gpu, change, Some(sfm)).await
}

/// [`field_with`] with no predictor helper installed.
pub async fn field_without_predictor(gpu: Option<GpuInfo>) -> Field {
    field_assembled(gpu, |_| {}, None, false).await
}

async fn field_built(
    gpu: Option<GpuInfo>,
    change: impl FnOnce(&mut ColmapInstall),
    sfm: Option<Arc<dyn SfmRunner>>,
) -> Field {
    field_assembled(gpu, change, sfm, true).await
}

async fn field_assembled(
    gpu: Option<GpuInfo>,
    change: impl FnOnce(&mut ColmapInstall),
    sfm: Option<Arc<dyn SfmRunner>>,
    predictor_installed: bool,
) -> Field {
    let freeze = freeze();
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();
    let archive = Archive::new(dir.path().join("sorties"));
    let mut colmap = install(dir.path());
    change(&mut colmap);
    let wall = SystemTime::UNIX_EPOCH
        + Duration::from_millis(u64::try_from(DISARMED_AT).unwrap())
        + Duration::from_secs(60);
    let kept = Kept {
        runner: Arc::new(FakeRunner {
            script: Mutex::default(),
            calls: Mutex::default(),
            started: watch::channel(0).0,
            release: Arc::new(Notify::new()),
            archive: archive.root().to_owned(),
            poses: Mutex::default(),
        }),
        sfm,
        store,
        archive,
        fleet: FieldFleet::new(),
        companion: FieldCompanion::default(),
        plans: Arc::default(),
        machine: Arc::new(FakeMachine {
            gpu: Mutex::new(gpu),
            wddm: AtomicBool::new(false),
            sampled: Mutex::default(),
            free_vram: Mutex::new(Some(FREE_VRAM)),
        }),
        sink: Arc::default(),
        predictor: Arc::default(),
        predictor_installed,
        settings: Arc::default(),
        registered: Arc::default(),
        colmap,
        holds: Arc::default(),
        clock: Arc::new(PausedClock {
            wall,
            mono: std::time::Instant::now(),
            tokio: tokio::time::Instant::now(),
        }),
        dir,
        freeze,
    };
    open(kept).await
}

async fn open(kept: Kept) -> Field {
    let guard = ArmedGuard::new(kept.fleet.clone(), Arc::new(SystemClock));
    let retrievals = Retrievals::open(RetrievalParts {
        store: kept.store.clone(),
        archive: kept.archive.clone(),
        guard: guard.clone(),
        vehicles: kept.fleet.clone(),
        listings: Arc::new(kept.companion.clone()),
        files: Arc::new(kept.companion.clone()),
        releases: Arc::new(kept.companion.clone()),
        on_indexed: Arc::new(|| {}),
        on_deleted: Arc::new(|| {}),
        chunk_bytes: CHUNK_BYTES,
    })
    .await
    .unwrap();
    let registered = Arc::clone(&kept.registered);
    let settings = Arc::clone(&kept.settings);
    let analyses = FieldAnalyses::open(FieldAnalysisParts {
        store: kept.store.clone(),
        retrievals: retrievals.clone(),
        guard: guard.clone(),
        registered: Arc::new(move || {
            registered
                .lock()
                .unwrap()
                .iter()
                .map(|id| Sysid::new(*id).unwrap())
                .collect()
        }),
        context: Arc::new(Cameras),
        plans: kept.plans.clone(),
        ground: Arc::new(Ground),
        machine: kept.machine.clone(),
        sink: kept.sink.clone(),
        runner: match &kept.sfm {
            Some(sfm) => Arc::clone(sfm),
            None => kept.runner.clone(),
        },
        predictor: kept
            .predictor_installed
            .then(|| kept.predictor.clone() as Arc<dyn PredictorRunner>),
        colmap: kept.colmap.clone(),
        work_root: kept.dir.path().join("field-analysis"),
        gcs_id: "gcs-field-1".to_owned(),
        settings: Arc::new(move || settings.lock().unwrap().clone()),
        clock: kept.clock.clone(),
        on_state: Some(kept.holds.hook()),
    })
    .await
    .unwrap();
    let readers = analyses.clone();
    let deletions = Deletions::new(DeletionParts {
        retrievals: retrievals.clone(),
        release_readers: Some(Arc::new(move |key: SortieKey| {
            let readers = readers.clone();
            Box::pin(async move { readers.release(&key).await })
        })),
        after_commit: None,
    });
    let role = Arc::new(Mutex::new(Role::Operator));
    let api = Api::new(ApiContext::new(
        kept.store.clone(),
        Arc::new(Session(Arc::clone(&role))),
    ))
    .nest(PREFIX, ops_records::field_analysis_routes(analyses.clone()))
    .nest(PREFIX, ops_records::retrieval_routes(retrievals.clone()))
    .nest(PREFIX, ops_records::deletion_routes(deletions.clone()));
    let (router, _) = api.into_parts();
    let (signals, receiver) = mpsc::channel(64);
    let auto = AutoRetrieval::spawn(AutoParts {
        retrievals: retrievals.clone(),
        vehicles: kept.fleet.clone(),
        guard,
        listings: Arc::new(kept.companion.clone()),
        signals: receiver,
    });
    let field = Field {
        kept,
        router,
        retrievals,
        deletions,
        analyses,
        role,
        auto,
        signals,
    };
    field.until_lists(1).await;
    field
}

impl Field {
    pub fn fleet(&self) -> &FieldFleet {
        &self.kept.fleet
    }

    pub fn companion(&self) -> &FieldCompanion {
        &self.kept.companion
    }

    pub fn plans(&self) -> &Plans {
        &self.kept.plans
    }

    pub fn runner(&self) -> &FakeRunner {
        &self.kept.runner
    }

    pub fn predictor(&self) -> &FakePredictorRunner {
        &self.kept.predictor
    }

    pub fn sink(&self) -> &FakeSink {
        &self.kept.sink
    }

    pub fn machine(&self) -> &FakeMachine {
        &self.kept.machine
    }

    pub fn holds(&self) -> &StateHolds {
        &self.kept.holds
    }

    pub fn colmap(&self) -> &ColmapInstall {
        &self.kept.colmap
    }

    pub fn register(&self, sysids: &[u8]) {
        *self.kept.registered.lock().unwrap() = sysids.to_vec();
    }

    pub fn settings(&self, change: impl FnOnce(&mut FieldAnalysisSettings)) {
        change(&mut self.kept.settings.lock().unwrap());
    }

    pub fn wall_ms(&self) -> i64 {
        let wall = self.kept.clock.now().wall;
        i64::try_from(
            wall.duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    }

    async fn until_lists(&self, count: usize) {
        loop {
            if *self.kept.companion.lists.lock().unwrap() >= count {
                break;
            }
            tokio::task::yield_now().await;
        }
        settle().await;
    }

    /// Moves the paused clock, and the analyser's with it.
    pub async fn advance(&self, by: Duration) {
        tokio::time::advance(by).await;
        settle().await;
    }

    async fn signal(&self, armed: Armed) {
        self.signals
            .send(ArmedSignal::Changed {
                sysid: Sysid::new(SYSID).unwrap(),
                armed,
            })
            .await
            .unwrap();
        while self.signals.capacity() != self.signals.max_capacity() {
            tokio::task::yield_now().await;
        }
        settle().await;
    }

    /// Vehicle 3 arms, flies `flight`, lands, and the watcher's landing job of it verifies.
    pub async fn fly(&self, flight: &Flight, plan: FieldPlan) {
        self.kept.plans.set(flight, plan);
        self.kept.runner.learn(flight);
        self.advance(sec(1)).await;
        self.kept.fleet.set(SYSID, Seen::Armed);
        self.signal(Armed::Armed).await;
        self.kept.companion.offer(flight);
        self.advance(sec(1)).await;
        self.kept.fleet.set(SYSID, Seen::Disarmed);
        self.signal(Armed::Disarmed).await;
        self.advance(sec(5)).await;
        self.until_landing_verified(&flight.sortie).await;
        // Read once the landing is in, so a wait on a fake after it fails at once when no
        // analyser runs, instead of waiting for ever.
        drop(self.analyses.subscribe());
    }

    pub async fn until_landing_verified(&self, sortie: &str) {
        self.retrievals
            .subscribe()
            .wait_for(|book: &RetrievalBook| {
                book.values().any(|job| {
                    job.sortie_id == sortie
                        && job.trigger == RetrievalTrigger::Landing
                        && job.state == RetrievalState::Verified
                })
            })
            .await
            .unwrap();
        settle().await;
    }

    pub fn book(&self) -> FieldAnalysisBook {
        self.analyses.subscribe().borrow().clone()
    }

    /// The newest analysis that includes `sortie`, once `done` holds for it.
    pub async fn until(
        &self,
        sortie: &str,
        done: impl Fn(&FieldAnalysis) -> bool,
    ) -> FieldAnalysis {
        let mut book = self.analyses.subscribe();
        let found = book
            .wait_for(|book| newest_of(book, sortie).is_some_and(&done))
            .await
            .unwrap();
        let analysis = newest_of(&found, sortie).unwrap().clone();
        drop(found);
        settle().await;
        analysis
    }

    pub async fn until_state(&self, sortie: &str, state: FieldState) -> FieldAnalysis {
        self.until(sortie, |analysis| analysis.state == state).await
    }

    /// The analysis once it is `planned`, `not_analysable`, `abandoned` or `interrupted`.
    pub async fn until_done(&self, sortie: &str) -> FieldAnalysis {
        self.until(sortie, |analysis| {
            matches!(
                analysis.state,
                FieldState::Planned
                    | FieldState::NotAnalysable
                    | FieldState::Abandoned
                    | FieldState::Interrupted
            )
        })
        .await
    }

    pub async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header("host", "localhost");
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 << 20)
            .await
            .unwrap();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    pub async fn get(&self, flight: &Flight) -> (StatusCode, Value) {
        self.call(
            "GET",
            &format!("/sorties/{DEVICE}/{}/field-analysis", flight.sortie),
            None,
        )
        .await
    }

    pub async fn post(&self, flight: &Flight, body: Value) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("/sorties/{DEVICE}/{}/field-analysis", flight.sortie),
            Some(body),
        )
        .await
    }

    pub async fn delete(&self, flight: &Flight) -> (StatusCode, Value) {
        *self.role.lock().unwrap() = Role::Admin;
        let answer = self
            .call(
                "DELETE",
                &format!("/sorties/{DEVICE}/{}", flight.sortie),
                Some(json!({ "reason": "test flight, not needed" })),
            )
            .await;
        *self.role.lock().unwrap() = Role::Operator;
        answer
    }

    /// Every `retrieval_jobs` row: `(id, sortie, trigger, state, reason, paths)`.
    pub async fn jobs(&self) -> Vec<JobRow> {
        self.kept
            .store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT id, sortie_id, trigger, state, reason, files_json
                         FROM retrieval_jobs ORDER BY id",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        let files: String = row.get(5)?;
                        let mut paths: Vec<String> =
                            serde_json::from_str::<Vec<SortieFile>>(&files)
                                .unwrap()
                                .into_iter()
                                .map(|file| file.path)
                                .collect();
                        paths.sort();
                        Ok(JobRow {
                            id: row.get(0)?,
                            sortie: row.get(1)?,
                            trigger: row.get(2)?,
                            state: row.get(3)?,
                            reason: row.get(4)?,
                            paths,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }

    /// The jobs once one of them satisfies `found`.
    pub async fn until_job(&self, found: impl Fn(&JobRow) -> bool) -> JobRow {
        loop {
            if let Some(job) = self.jobs().await.into_iter().find(&found) {
                settle().await;
                return job;
            }
            tokio::task::yield_now().await;
        }
    }

    /// The `params` of every audit row of `kind`, in order.
    pub async fn audits(&self, kind: &'static str) -> Vec<Value> {
        self.kept
            .store
            .read(move |conn| {
                let mut rows = conn
                    .prepare("SELECT params_json FROM audit_events WHERE kind = ?1 ORDER BY id")?;
                let read = rows
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(read)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|params| serde_json::from_str(&params).unwrap())
            .collect()
    }

    /// Stops the analyser, the watcher and the retrievals, and opens all three again on the same
    /// store, archive and ports, as a GCS restart does.
    pub async fn restart(self) -> Field {
        self.analyses.stop().await;
        self.auto.stop().await;
        self.retrievals.stop().await;
        let lists = *self.kept.companion.lists.lock().unwrap();
        let field = open(self.kept).await;
        field.until_lists(lists + 1).await;
        field
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRow {
    pub id: i64,
    pub sortie: String,
    pub trigger: String,
    pub state: String,
    pub reason: Option<String>,
    pub paths: Vec<String>,
}

pub fn newest_of<'a>(book: &'a FieldAnalysisBook, sortie: &str) -> Option<&'a FieldAnalysis> {
    book.values()
        .rev()
        .find(|analysis| analysis.sorties.iter().any(|s| s.sortie_id == sortie))
}

/// The analysis JSON of a `GET` or `POST` answer.
pub fn notes(analysis: &Value) -> Vec<String> {
    analysis["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note.as_str().unwrap().to_owned())
        .collect()
}

pub fn stages(analysis: &Value) -> Vec<String> {
    analysis["stages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| stage["stage"].as_str().unwrap().to_owned())
        .collect()
}
