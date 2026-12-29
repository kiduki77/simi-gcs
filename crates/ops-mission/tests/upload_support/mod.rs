//! The mission upload routes (G4-09) over `safety_support`'s fake vehicle: a fake of the upload's
//! vehicle port that hears the same board, a fake pre-upload gate and altitude limit, a terrain
//! world, kept airspace, and the saved plans, behind a logged-in operator.
//!
//! The vehicle port answers its state from the fake board (firmware, version, epoch) unless a test
//! overrides it, gives a home where told, and receives a mission the way the link does: encoded by
//! the firmware's codec, so `received` is what MISSION_ITEM_INT carried. Its send can be held, so a
//! test acts between the safety push and the mission transaction without sleeping. Its mission
//! clear (G4-11) is counted, can fail, and can be held the same way.
//!
//! The port's read answers the mission the vehicle holds: what the last send stored, or what a
//! test put there in its place (another GCS's upload, the firmware's own rewrites). A read can be
//! held or fail the same way a send can.
//!
//! For a resume (G4-12) the port shows the vehicle as a test sets it, on the ground at [`HOME`]
//! by default, and the other vehicles a test puts in the fleet. Its resume steps are recorded,
//! answer what a test scripts, all four steps by default, and can be held the same way.
//!
//! Shared with `apps/simi-gcs` tests through `#[path]`, so it uses no crate `simi-gcs` lacks, and
//! reaches `safety_support` as a sibling module.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, header};
use ops_api::link::BoxFuture;
use ops_api::{
    AglLimit, Airborne, AltitudeLimit, Armed, ArmedBasis, Downloaded, FixType, LimitUnreadable,
    LinkEpoch, MissionError, Stamp, Sysid,
};
use ops_mission::http::FenceSource;
use ops_mission::plan::PlanPoint;
use ops_mission::safety::{HeldPush, SafetyVehicle};
use ops_mission::terrain::{
    Download, Glo30Remote, RETRY_AFTER, Terrain, TerrainConfig, glo30_tile_name,
};
use ops_mission::upload::http::{UploadApi, routes};
use ops_mission::upload::resume::{ResumeStep, ResumeStepFailure, ResumeView, VehicleView};
use ops_mission::upload::{
    GateRefusal, HomeFault, HomeReading, MissionAtArm, StateRefusal, UploadGate, UploadState,
    UploadVehicle, mission_at_arm,
};
use ops_mission::vworld::client::{ApiKey, Feature};
use ops_mission::vworld::layers::{LayerKind, layers_of};
use ops_mission::vworld::store::{FetchStatus, LayerFetch, SpatialStore};
use ops_mission::vworld::{Bbox, SpatialHost};
use ops_mission::{Library, OrderedMission, PlanFences};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator};
use simi_mavlink::{GCS_COMPONENT_ID, GCS_SYSTEM_ID, MissionCodec, MissionKind, Profile, WireItem};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tiff::encoder::{TiffEncoder, colortype};
use tiff::tags::Tag;
use tokio::sync::watch;
use tower::ServiceExt;

use super::safety_support::{FakeVehicle, Rig, S1, Vehicle, operator};

pub const PREFIX: &str = "/api/ops/v1";
pub const UPLOAD: &str = "/api/ops/v1/vehicles/1/mission";
pub const UPLOADS: &str = "/api/ops/v1/vehicles/1/mission/uploads";
pub const VERIFY: &str = "/api/ops/v1/vehicles/1/mission/verify";
pub const RESUME: &str = "/api/ops/v1/vehicles/1/mission/resume";

/// Where the vehicle stands: on [`GROUND_M`] in the tile N37 E127.
pub const HOME: PlanPoint = PlanPoint {
    lat_deg: 37.5,
    lon_deg: 127.44,
};
pub const GROUND_M: f32 = 100.0;
pub const VOID: f32 = -32768.0;
/// Posts a degree of the terrain world: one post about 930 m north-south.
pub const PPD: u32 = 120;
pub const POST_DEG: f64 = 1.0 / PPD as f64;
pub const LIMIT_M: u32 = 120;

// ---------------------------------------------------------------------------------------------
// Terrain.

/// A GLO-30-laid-out tile at [`PPD`] posts a degree, heights from `height(lat, lon)`.
fn tile_bytes(lat: i16, lon: i16, height: &dyn Fn(f64, f64) -> f32) -> Vec<u8> {
    let step = 1.0 / f64::from(PPD);
    let mut values = Vec::with_capacity((PPD * PPD) as usize);
    for row in 0..PPD {
        for col in 0..PPD {
            values.push(height(
                f64::from(lat) + 1.0 - f64::from(row) * step,
                f64::from(lon) + f64::from(col) * step,
            ));
        }
    }
    let mut bytes = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
    let mut image = encoder
        .new_image::<colortype::Gray32Float>(PPD, PPD)
        .unwrap();
    let tags = image.encoder();
    tags.write_tag(Tag::ModelPixelScaleTag, &[step, step, 0.0][..])
        .unwrap();
    tags.write_tag(
        Tag::ModelTiepointTag,
        &[0.0, 0.0, 0.0, f64::from(lon), f64::from(lat) + 1.0, 0.0][..],
    )
    .unwrap();
    let keys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 2, 2048, 0, 1, 4326];
    tags.write_tag(Tag::GeoKeyDirectoryTag, &keys[..]).unwrap();
    tags.write_tag(Tag::GdalNodata, "-32768").unwrap();
    image.rows_per_strip(3).unwrap();
    image.write_data(&values).unwrap();
    bytes.into_inner()
}

struct Offline;

impl Glo30Remote for Offline {
    fn enabled(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    fn download<'a>(&'a self, _: &'a str, _: &'a Path) -> BoxFuture<'a, Result<Download, String>> {
        Box::pin(async { Err("offline".to_owned()) })
    }
}

pub struct Ground {
    pub terrain: Terrain,
    _dir: TempDir,
}

/// The tile N37 E127 with heights from `height(lat, lon)`, and no online fallback.
pub fn ground(height: impl Fn(f64, f64) -> f32) -> Ground {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{}.tif", glo30_tile_name(37, 127)));
    std::fs::write(path, tile_bytes(37, 127, &height)).unwrap();
    let terrain = Terrain::new(
        TerrainConfig {
            dir: dir.path().to_owned(),
            posts_per_degree: PPD,
            memory_budget_bytes: 64 << 20,
            online_wait: Duration::from_millis(300),
            retry_after: RETRY_AFTER,
        },
        Arc::new(Offline),
    );
    Ground { terrain, _dir: dir }
}

pub fn flat(_: f64, _: f64) -> f32 {
    GROUND_M
}

/// [`GROUND_M`] with a round hill `top_m` above it at `(lat, lon)`, `sigma_deg` wide.
pub fn hill(lat: f64, lon: f64, top_m: f64, sigma_deg: f64) -> impl Fn(f64, f64) -> f32 {
    move |p_lat, p_lon| {
        let d = ((p_lat - lat) / sigma_deg).powi(2) + ((p_lon - lon) / sigma_deg).powi(2);
        (f64::from(GROUND_M) + top_m * (-d).exp()) as f32
    }
}

/// [`GROUND_M`] with no data in the 3 by 3 posts around `(lat, lon)`.
pub fn void_at(lat: f64, lon: f64) -> impl Fn(f64, f64) -> f32 {
    move |p_lat, p_lon| {
        let near = |a: f64, b: f64| (a - b).abs() < POST_DEG + 1e-6;
        if near(p_lat, lat) && near(p_lon, lon) {
            VOID
        } else {
            GROUND_M
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Plans and requests.

pub fn step(id: &str, item: Value) -> Value {
    let mut step = json!({ "id": id });
    step["item"] = item;
    step
}

pub fn takeoff(m: f64) -> Value {
    step(
        "takeoff",
        json!({ "kind": "takeoff", "alt": { "m": m, "frame": "relative" } }),
    )
}

/// A waypoint `m` above home (`relative`), sea level (`amsl`) or the ground (`terrain`).
pub fn waypoint(id: &str, lat: f64, lon: f64, m: f64, frame: &str) -> Value {
    step(
        id,
        json!({ "kind": "waypoint", "at": { "lat_deg": lat, "lon_deg": lon },
                "alt": { "m": m, "frame": frame }, "hold_s": 0, "accept_radius_m": 0 }),
    )
}

/// A v1 plan without lanes: `head`, then `end` (`rtl` or `land`), with the safety profile
/// `safety`.
pub fn plan(head: &[Value], end: &str, safety: &Value) -> Value {
    json!({
        "version": 1, "name": "upload", "fences": [], "safety": safety,
        "head": head, "lanes": [], "tail": [step("end", json!({ "kind": end }))],
    })
}

/// A short hop north-east of [`HOME`] over flat ground and back, with a return altitude the
/// vehicle does not hold yet, so the push writes `RTL_ALT`.
pub fn hop() -> Value {
    plan(
        &[
            takeoff(30.0),
            waypoint("w0", 37.505, 127.445, 50.0, "relative"),
            waypoint("w1", 37.505, 127.45, 50.0, "relative"),
        ],
        "rtl",
        &json!({ "rtl_alt_m": 40.0 }),
    )
}

pub fn rtl_choice() -> Value {
    json!({ "action": "rtl", "gcs_timeout_s": 10 })
}

/// The upload of `key` at `revision` with an RTL link-loss choice, the airspace left unchecked
/// and acknowledged, and nothing else.
pub fn request(key: &str, revision: u32) -> Value {
    json!({
        "library_key": key,
        "revision": revision,
        "link_loss": rtl_choice(),
        "airspace_unverified_ack": true,
    })
}

// ---------------------------------------------------------------------------------------------
// The vehicle port.

/// What `next_home` does.
#[derive(Debug, Clone, Copy)]
pub enum HomeAnswer {
    /// A HOME_POSITION at this place, reporting this altitude above sea level.
    At(PlanPoint, f64),
    /// No HOME_POSITION ever comes.
    Never,
    Fault(HomeFault),
}

/// What `mission_at_arm(store, sysid, i64::MAX)` read inside one `mission_recorded` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Uploaded(i64),
    NoUpload,
    Unknown,
    ReadFailed,
}

pub struct FakeUploads {
    board: Arc<FakeVehicle>,
    store: Store,
    /// Each `mission_recorded` call: the sysid, and what the records said inside the call once a
    /// test asked for that with [`FakeUploads::read_records_when_recorded`].
    recorded: watch::Sender<Vec<(u8, Option<Recorded>)>>,
    read_when_recorded: Mutex<bool>,
    airborne: Mutex<Airborne>,
    gps_fix: Mutex<Option<FixType>>,
    refusal: Mutex<Option<StateRefusal>>,
    /// The epoch the port reports instead of the board's, once set.
    epoch: Mutex<Option<LinkEpoch>>,
    home: Mutex<HomeAnswer>,
    states: Mutex<usize>,
    homes: Mutex<usize>,
    /// HOME_POSITION waits that reached the port, counted before they are held.
    homes_reached: watch::Sender<usize>,
    homes_open: watch::Sender<bool>,
    /// Each mission transaction's logical items, as the upload handed them over.
    logical: Mutex<Vec<Vec<WireItem>>>,
    /// Each mission the vehicle stored, as MISSION_ITEM_INT carried it.
    received: Mutex<Vec<Vec<WireItem>>>,
    faults: Mutex<VecDeque<MissionError>>,
    /// Sends that reached the port, counted before they are held.
    reached: watch::Sender<usize>,
    open: watch::Sender<bool>,
    /// The mission the vehicle holds, in its seq order.
    onboard: Mutex<Vec<WireItem>>,
    download_faults: Mutex<VecDeque<MissionError>>,
    /// Reads that reached the port, counted before they are held.
    downloads: watch::Sender<usize>,
    downloads_open: watch::Sender<bool>,
    clear_faults: Mutex<VecDeque<MissionError>>,
    /// Clears that reached the port, counted before they are held.
    clears: watch::Sender<usize>,
    clear_open: watch::Sender<bool>,
    /// The vehicle as a resume sees it, once a test changed it.
    view: Mutex<Option<VehicleView>>,
    /// The rest of the fleet as a resume sees it.
    others: Mutex<Vec<VehicleView>>,
    /// The item of each resume the port was asked to run.
    resumes: Mutex<Vec<u16>>,
    /// Resumes that reached the port, counted before they are held.
    resumes_reached: watch::Sender<usize>,
    resumes_open: watch::Sender<bool>,
    resume_answers: Mutex<VecDeque<Result<Vec<ResumeStep>, ResumeStepFailure>>>,
}

impl FakeUploads {
    fn new(board: Arc<FakeVehicle>, store: Store) -> FakeUploads {
        FakeUploads {
            board,
            store,
            recorded: watch::Sender::new(Vec::new()),
            read_when_recorded: Mutex::new(false),
            airborne: Mutex::new(Airborne::No),
            gps_fix: Mutex::new(None),
            refusal: Mutex::new(None),
            epoch: Mutex::new(None),
            home: Mutex::new(HomeAnswer::At(HOME, f64::from(GROUND_M))),
            states: Mutex::new(0),
            homes: Mutex::new(0),
            homes_reached: watch::Sender::new(0),
            homes_open: watch::Sender::new(true),
            logical: Mutex::new(Vec::new()),
            received: Mutex::new(Vec::new()),
            faults: Mutex::new(VecDeque::new()),
            reached: watch::Sender::new(0),
            open: watch::Sender::new(true),
            onboard: Mutex::new(Vec::new()),
            download_faults: Mutex::new(VecDeque::new()),
            downloads: watch::Sender::new(0),
            downloads_open: watch::Sender::new(true),
            clear_faults: Mutex::new(VecDeque::new()),
            clears: watch::Sender::new(0),
            clear_open: watch::Sender::new(true),
            view: Mutex::new(None),
            others: Mutex::new(Vec::new()),
            resumes: Mutex::new(Vec::new()),
            resumes_reached: watch::Sender::new(0),
            resumes_open: watch::Sender::new(true),
            resume_answers: Mutex::new(VecDeque::new()),
        }
    }

    pub fn set_airborne(&self, airborne: Airborne) {
        *self.airborne.lock().unwrap() = airborne;
    }

    pub fn set_gps_fix(&self, fix: Option<FixType>) {
        *self.gps_fix.lock().unwrap() = fix;
    }

    pub fn refuse(&self, refusal: StateRefusal) {
        *self.refusal.lock().unwrap() = Some(refusal);
    }

    /// From now on the port reports a new link epoch; the board keeps its own.
    pub fn change_epoch(&self) {
        *self.epoch.lock().unwrap() = Some(LinkEpoch::fresh());
    }

    pub fn answer_home(&self, answer: HomeAnswer) {
        *self.home.lock().unwrap() = answer;
    }

    /// The next transactions fail with these, in order.
    pub fn fail_sends(&self, faults: impl IntoIterator<Item = MissionError>) {
        self.faults.lock().unwrap().extend(faults);
    }

    /// From now on a HOME_POSITION wait holds before it answers, until released.
    pub fn hold_homes(&self) {
        self.homes_open.send_replace(false);
    }

    pub fn release_homes(&self) {
        self.homes_open.send_replace(true);
    }

    /// Waits until `count` HOME_POSITION waits reached the port.
    pub async fn homes_reached(&self, count: usize) {
        let mut reached = self.homes_reached.subscribe();
        let _ = reached.wait_for(|reached| *reached >= count).await;
    }

    pub fn hold_sends(&self) {
        self.open.send_replace(false);
    }

    pub fn release_sends(&self) {
        self.open.send_replace(true);
    }

    /// Waits until `count` sends reached the port.
    pub async fn reached(&self, count: usize) {
        let mut reached = self.reached.subscribe();
        let _ = reached.wait_for(|reached| *reached >= count).await;
    }

    /// The next clears fail with these, in order.
    pub fn fail_clears(&self, faults: impl IntoIterator<Item = MissionError>) {
        self.clear_faults.lock().unwrap().extend(faults);
    }

    pub fn hold_clears(&self) {
        self.clear_open.send_replace(false);
    }

    pub fn release_clears(&self) {
        self.clear_open.send_replace(true);
    }

    /// Waits until `count` clears reached the port.
    pub async fn clears_reached(&self, count: usize) {
        let mut clears = self.clears.subscribe();
        let _ = clears.wait_for(|clears| *clears >= count).await;
    }

    /// Clears that reached the port, whatever their result.
    pub fn clears(&self) -> usize {
        *self.clears.borrow()
    }

    pub fn logical(&self) -> Vec<Vec<WireItem>> {
        self.logical.lock().unwrap().clone()
    }

    pub fn received(&self) -> Vec<Vec<WireItem>> {
        self.received.lock().unwrap().clone()
    }

    pub fn homes_asked(&self) -> usize {
        *self.homes.lock().unwrap()
    }

    pub fn states_read(&self) -> usize {
        *self.states.lock().unwrap()
    }

    /// The mission the vehicle holds.
    pub fn onboard(&self) -> Vec<WireItem> {
        self.onboard.lock().unwrap().clone()
    }

    /// The vehicle holds `items` from now on, as if another GCS uploaded them.
    pub fn set_onboard(&self, items: Vec<WireItem>) {
        *self.onboard.lock().unwrap() = items;
    }

    /// Changes the mission the vehicle holds in place.
    pub fn edit_onboard(&self, edit: impl FnOnce(&mut Vec<WireItem>)) {
        edit(&mut self.onboard.lock().unwrap());
    }

    /// The next reads fail with these, in order.
    pub fn fail_downloads(&self, faults: impl IntoIterator<Item = MissionError>) {
        self.download_faults.lock().unwrap().extend(faults);
    }

    pub fn hold_downloads(&self) {
        self.downloads_open.send_replace(false);
    }

    pub fn release_downloads(&self) {
        self.downloads_open.send_replace(true);
    }

    /// Reads that reached the port.
    pub fn downloads(&self) -> usize {
        *self.downloads.borrow()
    }

    /// Waits until `count` reads reached the port.
    pub async fn downloads_reached(&self, count: usize) {
        let mut downloads = self.downloads.subscribe();
        let _ = downloads.wait_for(|downloads| *downloads >= count).await;
    }

    /// The vehicle as a resume sees it: disarmed on the ground at [`HOME`] in its board's
    /// firmware, with no MISSION_CURRENT, until a test changes it.
    pub fn own_view(&self) -> VehicleView {
        if let Some(view) = self.view.lock().unwrap().clone() {
            return view;
        }
        let (profile, _, _) = self.current();
        VehicleView {
            sysid: Sysid::new(S1).unwrap(),
            profile,
            trusted: true,
            armed_fresh: Some(Armed::Disarmed),
            armed_last: Some(Armed::Disarmed),
            armed_basis: Some(ArmedBasis::Telemetry),
            mode: None,
            mission: None,
            position: Some(HOME),
            alt_above_home_m: Some(0.0),
            home: Some(HOME),
        }
    }

    /// Changes the vehicle as a resume sees it from now on.
    pub fn set_view(&self, edit: impl FnOnce(&mut VehicleView)) {
        let mut view = self.own_view();
        edit(&mut view);
        *self.view.lock().unwrap() = Some(view);
    }

    /// The other vehicles of the fleet from now on.
    pub fn set_others(&self, others: Vec<VehicleView>) {
        *self.others.lock().unwrap() = others;
    }

    /// The item of each resume the port was asked to run, in order.
    pub fn resumes(&self) -> Vec<u16> {
        self.resumes.lock().unwrap().clone()
    }

    /// The next resumes answer these, in order.
    pub fn answer_resumes(
        &self,
        answers: impl IntoIterator<Item = Result<Vec<ResumeStep>, ResumeStepFailure>>,
    ) {
        self.resume_answers.lock().unwrap().extend(answers);
    }

    pub fn hold_resumes(&self) {
        self.resumes_open.send_replace(false);
    }

    pub fn release_resumes(&self) {
        self.resumes_open.send_replace(true);
    }

    /// Waits until `count` resumes reached the port.
    pub async fn resumes_reached(&self, count: usize) {
        let mut reached = self.resumes_reached.subscribe();
        let _ = reached.wait_for(|reached| *reached >= count).await;
    }

    /// From now on each `mission_recorded` call reads the records before it returns, so a test
    /// sees what was committed when the hook fired.
    pub fn read_records_when_recorded(&self) {
        *self.read_when_recorded.lock().unwrap() = true;
    }

    /// Every `mission_recorded` call so far, in order.
    pub fn recorded(&self) -> Vec<(u8, Option<Recorded>)> {
        self.recorded.borrow().clone()
    }

    /// Waits until `count` `mission_recorded` calls were made.
    pub async fn recorded_reached(&self, count: usize) {
        let mut recorded = self.recorded.subscribe();
        let _ = recorded.wait_for(|recorded| recorded.len() >= count).await;
    }

    /// `mission_at_arm` is async and the hook is not, so the read runs to its end on a thread
    /// of its own while the hook waits.
    fn read_records(&self, id: Sysid) -> Recorded {
        let store = self.store.clone();
        let read = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for the read")
                .block_on(mission_at_arm(&store, id, i64::MAX))
        })
        .join()
        .expect("the read thread");
        match read {
            Ok(MissionAtArm::Uploaded(held)) => Recorded::Uploaded(held.id),
            Ok(MissionAtArm::NoUpload) => Recorded::NoUpload,
            Ok(MissionAtArm::Unknown) => Recorded::Unknown,
            Err(_) => Recorded::ReadFailed,
        }
    }

    fn current(&self) -> (Profile, Option<simi_mavlink::FirmwareVersion>, LinkEpoch) {
        let board = self.board.lock();
        let epoch = self.epoch.lock().unwrap().unwrap_or(board.epoch);
        (
            Profile::Resolved {
                firmware: board.firmware,
            },
            board.version,
            epoch,
        )
    }
}

impl UploadVehicle for FakeUploads {
    fn state(&self, id: Sysid, _now: Instant) -> Result<UploadState, StateRefusal> {
        assert_eq!(id.get(), S1);
        *self.states.lock().unwrap() += 1;
        if let Some(refusal) = *self.refusal.lock().unwrap() {
            return Err(refusal);
        }
        let (profile, firmware_version, epoch) = self.current();
        Ok(UploadState {
            profile,
            firmware_version,
            epoch,
            airborne: *self.airborne.lock().unwrap(),
            gps_fix: *self.gps_fix.lock().unwrap(),
        })
    }

    fn next_home(&self, id: Sysid) -> BoxFuture<'_, Result<HomeReading, HomeFault>> {
        assert_eq!(id.get(), S1);
        *self.homes.lock().unwrap() += 1;
        let answer = *self.home.lock().unwrap();
        let (_, _, epoch) = self.current();
        Box::pin(async move {
            self.homes_reached.send_modify(|reached| *reached += 1);
            let mut open = self.homes_open.subscribe();
            let _ = open.wait_for(|open| *open).await;
            match answer {
                HomeAnswer::At(position, reported_amsl_m) => Ok(HomeReading {
                    position,
                    reported_amsl_m,
                    at: Stamp::now(),
                    epoch,
                }),
                HomeAnswer::Never => std::future::pending().await,
                HomeAnswer::Fault(fault) => Err(fault),
            }
        })
    }

    fn send_mission<'a>(
        &'a self,
        id: Sysid,
        items: &'a [WireItem],
        _pushed: &'a HeldPush,
    ) -> BoxFuture<'a, Result<(), MissionError>> {
        assert_eq!(id.get(), S1);
        Box::pin(async move {
            self.logical.lock().unwrap().push(items.to_vec());
            self.reached.send_modify(|reached| *reached += 1);
            let mut open = self.open.subscribe();
            let _ = open.wait_for(|open| *open).await;
            if let Some(fault) = self.faults.lock().unwrap().pop_front() {
                return Err(fault);
            }
            let (profile, version, _) = self.current();
            let wire = MissionCodec::for_vehicle(profile, version)
                .and_then(|codec| codec.encode(items))
                .map_err(MissionError::Codec)?;
            *self.onboard.lock().unwrap() = wire.clone();
            self.received.lock().unwrap().push(wire);
            Ok(())
        })
    }

    fn download_mission(
        &self,
        id: Sysid,
    ) -> BoxFuture<'_, Result<Downloaded<Vec<WireItem>>, MissionError>> {
        assert_eq!(id.get(), S1);
        Box::pin(async move {
            self.downloads.send_modify(|downloads| *downloads += 1);
            let mut open = self.downloads_open.subscribe();
            let _ = open.wait_for(|open| *open).await;
            if let Some(fault) = self.download_faults.lock().unwrap().pop_front() {
                return Err(fault);
            }
            let wire: Vec<_> = self
                .onboard()
                .iter()
                .enumerate()
                .map(|(seq, item)| {
                    item.to_wire(
                        seq as u16,
                        GCS_SYSTEM_ID,
                        GCS_COMPONENT_ID,
                        MissionKind::Mission,
                    )
                })
                .collect();
            let (profile, version, _) = self.current();
            let decoded =
                MissionCodec::for_vehicle(profile, version).and_then(|codec| codec.decode(&wire));
            Ok(Downloaded { wire, decoded })
        })
    }

    fn clear_mission(&self, id: Sysid) -> BoxFuture<'_, Result<(), MissionError>> {
        assert_eq!(id.get(), S1);
        Box::pin(async move {
            self.clears.send_modify(|clears| *clears += 1);
            let mut open = self.clear_open.subscribe();
            let _ = open.wait_for(|open| *open).await;
            self.clear_faults
                .lock()
                .unwrap()
                .pop_front()
                .map_or(Ok(()), Err)
        })
    }

    fn resume_view(&self, id: Sysid, _now: Instant) -> Result<ResumeView, StateRefusal> {
        assert_eq!(id.get(), S1);
        if let Some(refusal) = *self.refusal.lock().unwrap() {
            return Err(refusal);
        }
        Ok(ResumeView {
            own: self.own_view(),
            others: self.others.lock().unwrap().clone(),
        })
    }

    fn resume(
        &self,
        id: Sysid,
        item: u16,
    ) -> BoxFuture<'_, Result<Vec<ResumeStep>, ResumeStepFailure>> {
        assert_eq!(id.get(), S1);
        Box::pin(async move {
            self.resumes.lock().unwrap().push(item);
            self.resumes_reached.send_modify(|reached| *reached += 1);
            let mut open = self.resumes_open.subscribe();
            let _ = open.wait_for(|open| *open).await;
            self.resume_answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    Ok(vec![
                        ResumeStep::SetCurrent,
                        ResumeStep::SetMode,
                        ResumeStep::Arm,
                        ResumeStep::MissionStart,
                    ])
                })
        })
    }

    fn mission_recorded(&self, id: Sysid) {
        let read = *self.read_when_recorded.lock().unwrap();
        let held = read.then(|| self.read_records(id));
        self.recorded
            .send_modify(|recorded| recorded.push((id.get(), held)));
    }
}

// ---------------------------------------------------------------------------------------------
// The gate, the limit, the fences, the airspace setting, the operator.

#[derive(Default)]
pub struct FakeGate {
    refusal: Mutex<Option<GateRefusal>>,
    /// The lane of each mission checked.
    pub seen: Mutex<Vec<Option<String>>>,
}

impl FakeGate {
    pub fn refuse(&self, refusal: GateRefusal) {
        *self.refusal.lock().unwrap() = Some(refusal);
    }
}

impl UploadGate for FakeGate {
    fn check<'a>(
        &'a self,
        id: Sysid,
        mission: &'a OrderedMission,
    ) -> BoxFuture<'a, Result<(), GateRefusal>> {
        assert_eq!(id.get(), S1);
        self.seen.lock().unwrap().push(mission.lane.clone());
        let refusal = self.refusal.lock().unwrap().clone();
        Box::pin(async move { refusal.map_or(Ok(()), Err) })
    }
}

pub struct FakeLimit(Mutex<Result<AglLimit, LimitUnreadable>>);

impl FakeLimit {
    pub fn set(&self, limit: Result<AglLimit, LimitUnreadable>) {
        *self.0.lock().unwrap() = limit;
    }
}

impl AltitudeLimit for FakeLimit {
    fn max_agl(&self) -> BoxFuture<'_, Result<AglLimit, LimitUnreadable>> {
        let limit = *self.0.lock().unwrap();
        Box::pin(async move { limit })
    }
}

/// The registered fences the plan check sees. None until a test sets them.
pub struct FakeFences(Mutex<PlanFences>);

impl FakeFences {
    pub fn set(&self, fences: PlanFences) {
        *self.0.lock().unwrap() = fences;
    }
}

impl FenceSource for FakeFences {
    fn plan_fences(&self) -> PlanFences {
        self.0.lock().unwrap().clone()
    }
}

pub const MAX_AGE_DAYS: u32 = 28;

struct AirspaceSetting;

impl SpatialHost for AirspaceSetting {
    fn key(&self) -> BoxFuture<'_, Option<ApiKey>> {
        Box::pin(async { None })
    }

    fn max_age_days(&self) -> BoxFuture<'_, u32> {
        Box::pin(async { MAX_AGE_DAYS })
    }
}

/// Every request is the operator of `safety_support::operator`, who is not an admin.
pub struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async { Ok(Some(operator())) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

// ---------------------------------------------------------------------------------------------
// Airspace kept in the store.

const DAY_MS: i64 = 86_400_000;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A square zone from (`west`, `south`) with sides `side` degrees long.
pub fn zone(id: &str, west: f64, south: f64, side: f64, properties: &Value) -> Feature {
    let (east, north) = (west + side, south + side);
    Feature {
        feature_id: id.into(),
        geometry: json!({
            "type": "MultiPolygon",
            "coordinates": [[[[west, south], [east, south], [east, north], [west, north], [west, south]]]],
        })
        .to_string(),
        properties: properties.to_string(),
        bbox: Bbox {
            west,
            south,
            east,
            north,
        },
    }
}

/// A prohibited zone, from the ground up, over the whole of [`hop`].
pub fn prohibited_over_hop() -> (&'static str, Feature) {
    (
        "LT_C_AISPRHC",
        zone(
            "p73a",
            127.442,
            37.502,
            0.006,
            &json!({ "prh_lbl_1": "RK P73A", "prh_lbl_2": "UNL", "prh_lbl_3": "GND" }),
        ),
    )
}

/// An alert zone, which only advises, over the whole of [`hop`].
pub fn advisory_over_hop() -> (&'static str, Feature) {
    (
        "LT_C_AISALTC",
        zone("alert-1", 127.442, 37.502, 0.006, &json!({})),
    )
}

// ---------------------------------------------------------------------------------------------
// The rig.

pub struct UploadRig {
    pub rig: Rig,
    /// What the upload routes were built with, for other routes over the same vehicle.
    pub api: UploadApi,
    pub fences: Arc<FakeFences>,
    pub uploads: Arc<FakeUploads>,
    pub gate: Arc<FakeGate>,
    pub limit: Arc<FakeLimit>,
    pub library: Library,
    pub spatial: SpatialStore,
    pub ground: Ground,
    router: Router,
}

impl UploadRig {
    /// ArduCopter 4.6.3, disarmed on the ground at [`HOME`] over flat ground.
    pub async fn ardupilot() -> UploadRig {
        UploadRig::new(Vehicle::ardupilot(), ground(flat)).await
    }

    pub async fn new(vehicle: Vehicle, ground: Ground) -> UploadRig {
        let rig = Rig::new(vehicle).await;
        let uploads = Arc::new(FakeUploads::new(
            Arc::clone(&rig.vehicle),
            rig.store.clone(),
        ));
        let gate = Arc::new(FakeGate::default());
        let limit = Arc::new(FakeLimit(Mutex::new(Ok(AglLimit::new(LIMIT_M).unwrap()))));
        let library = Library::new(rig.store.clone());
        let spatial = SpatialStore::new(rig.store.clone());
        let fences = Arc::new(FakeFences(Mutex::new(PlanFences::Loaded(Vec::new()))));
        let api = UploadApi {
            vehicle: Arc::clone(&uploads) as Arc<dyn UploadVehicle>,
            gate: Arc::clone(&gate) as Arc<dyn UploadGate>,
            safety: Arc::clone(&rig.vehicle) as Arc<dyn SafetyVehicle>,
            turns: rig.turns.clone(),
            guard: rig.guard.clone(),
            store: rig.store.clone(),
            cache: rig.cache.clone(),
            library: library.clone(),
            fences: Arc::clone(&fences) as Arc<dyn FenceSource>,
            terrain: ground.terrain.clone(),
            spatial: spatial.clone(),
            spatial_host: Arc::new(AirspaceSetting),
            limit: Arc::clone(&limit) as Arc<dyn AltitudeLimit>,
        };
        let (router, _) = Api::new(ApiContext::new(rig.store.clone(), Arc::new(Operator)))
            .nest(PREFIX, routes(api.clone()))
            .into_parts();
        UploadRig {
            rig,
            api,
            fences,
            uploads,
            gate,
            limit,
            library,
            spatial,
            ground,
            router,
        }
    }

    /// Saves `plan` as a new mission and returns its key, at revision 1.
    pub async fn save(&self, plan: Value) -> String {
        let plan = serde_json::from_value(plan).expect("a v1 plan");
        let mission = self
            .library
            .create(None, plan, operator())
            .await
            .expect("the plan saves");
        assert_eq!(mission.summary.revision, 1);
        mission.summary.key.as_str().to_owned()
    }

    pub async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        call_router(&self.router, method, path, body).await
    }

    /// `POST /vehicles/1/mission`.
    pub async fn upload(&self, body: &Value) -> (u16, Value) {
        self.call("POST", UPLOAD, Some(body)).await
    }

    /// `POST /vehicles/1/mission/verify`.
    pub async fn verify(&self) -> (u16, Value) {
        self.call("POST", VERIFY, None).await
    }

    /// `DELETE /vehicles/1/mission`.
    pub async fn clear(&self) -> (u16, Value) {
        self.call("DELETE", UPLOAD, None).await
    }

    /// `POST /vehicles/1/mission/resume`.
    pub async fn resume(&self, body: &Value) -> (u16, Value) {
        self.call("POST", RESUME, Some(body)).await
    }

    /// Saves [`hop`] and uploads it with [`request`].
    pub async fn upload_hop(&self) -> (u16, Value) {
        let key = self.save(hop()).await;
        self.upload(&request(&key, 1)).await
    }

    /// `GET /vehicles/1/mission/uploads`, newest first.
    pub async fn records(&self) -> Vec<Value> {
        let (status, body) = self.call("GET", UPLOADS, None).await;
        assert_eq!(status, 200, "{body}");
        body.as_array().expect("a list of uploads").clone()
    }

    /// Names of every PARAM_SET the board received.
    pub fn param_sets(&self) -> Vec<String> {
        self.rig.sent()
    }

    pub async fn audits(&self, kind: &'static str) -> Vec<Value> {
        self.rig.audits(kind).await
    }

    /// Runs `sql` on the store, as a test sets a trap for the upload's own writes.
    pub async fn execute(&self, sql: &'static str) {
        self.rig
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(sql).map_err(StoreError::from)
            })
            .await
            .unwrap();
    }

    /// Replaces the recorded wire of upload `id`, as a test sets up a record the planner never
    /// writes.
    pub async fn rewrite_wire(&self, id: i64, wire: &Value) {
        let text = wire.to_string();
        self.rig
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE mission_uploads SET wire_json = ?2 WHERE id = ?1",
                    (id, text),
                )
                .map_err(StoreError::from)
            })
            .await
            .unwrap();
    }

    /// The vehicle holds `items` and upload `id` says it sent them, wire and logical items alike,
    /// as a test sets up a mission the planner never makes.
    pub async fn hold_mission(&self, id: i64, items: &[WireItem]) {
        let text = wire_json(items).to_string();
        self.rig
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE mission_uploads SET wire_json = ?2, \
                     record_json = json_set(record_json, '$.items', json(?2)) WHERE id = ?1",
                    (id, text),
                )
                .map_err(StoreError::from)
            })
            .await
            .unwrap();
        self.uploads.set_onboard(items.to_vec());
    }

    /// A copy of upload `id` as vehicle `sysid`'s own, as if this GCS uploaded the same mission
    /// to it. Returns the copy's id.
    pub async fn copy_upload(&self, id: i64, sysid: u8) -> i64 {
        self.rig
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO mission_uploads (sysid, library_key, revision, lane_id, actor, \
                     started_at_ms, finished_at_ms, outcome, failure_json, record_json, \
                     wire_json, cleared_at_ms, last_verify_json) \
                     SELECT ?2, library_key, revision, lane_id, actor, started_at_ms, \
                     finished_at_ms, outcome, failure_json, json_set(record_json, '$.sysid', ?2), \
                     wire_json, cleared_at_ms, last_verify_json FROM mission_uploads WHERE id = ?1",
                    (id, i64::from(sysid)),
                )
                .map_err(StoreError::from)?;
                Ok::<_, StoreError>(tx.last_insert_rowid())
            })
            .await
            .unwrap()
    }

    /// The text of `sql`'s first column in every row, as a test reads a column no route shows.
    pub async fn texts(&self, sql: &'static str) -> Vec<Option<String>> {
        self.rig
            .store
            .read(move |conn| {
                let mut statement = conn.prepare(sql).map_err(StoreError::from)?;
                let rows = statement
                    .query_map([], |row| row.get::<_, Option<String>>(0))
                    .map_err(StoreError::from)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(StoreError::from)?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }

    /// One region around [`HOME`] with every airspace layer fetched a day ago and complete,
    /// holding `features` by layer.
    pub async fn keep_airspace(&self, features: &[(&'static str, Feature)]) {
        let region = self
            .spatial
            .create_region(
                "현장".into(),
                Bbox {
                    west: 127.40,
                    south: 37.47,
                    east: 127.50,
                    north: 37.53,
                },
                "admin".into(),
                now_ms() - 2 * DAY_MS,
            )
            .await
            .unwrap()
            .id;
        for layer in
            layers_of(LayerKind::AirspaceBlocking).chain(layers_of(LayerKind::AirspaceAdvisory))
        {
            let mine: Vec<Feature> = features
                .iter()
                .filter(|(id, _)| *id == layer.id)
                .map(|(_, feature)| feature.clone())
                .collect();
            let fetch = LayerFetch {
                fetched_at: now_ms() - DAY_MS,
                source_updated_at: None,
                feature_count: mine.len() as u64,
                status: FetchStatus::Complete,
            };
            assert!(
                self.spatial
                    .replace_layer(region, layer.id, fetch, mine)
                    .await
                    .unwrap()
            );
        }
    }
}

/// One request to `router` as the operator. A body that is not JSON reads as `null`.
pub async fn call_router(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost");
    let body = match body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The refusal's `code` and `params`.
pub fn refusal(body: &Value) -> (&str, &Value) {
    (body["code"].as_str().unwrap_or_default(), &body["params"])
}

/// A MISSION_ITEM_INT as the upload record keeps it, field by field. Floats compare as the f32
/// the vehicle stores.
pub fn same_item(kept: &Value, item: &WireItem, seq: usize) -> bool {
    // A parameter that is not a number (NaN, "leave as is") is kept as JSON null.
    let float = |name: &str, value: f32| match kept[name].as_f64() {
        Some(v) => v as f32 == value,
        None => kept[name].is_null() && value.is_nan(),
    };
    kept["seq"].as_u64() == Some(seq as u64)
        && kept["frame"].as_u64() == Some(item.frame as u64)
        && kept["command"].as_u64() == Some(item.command as u64)
        && kept["current"].as_u64() == Some(u64::from(item.current))
        && kept["autocontinue"].as_u64() == Some(u64::from(item.autocontinue))
        && float("param1", item.params[0])
        && float("param2", item.params[1])
        && float("param3", item.params[2])
        && float("param4", item.params[3])
        && kept["x"].as_i64() == Some(i64::from(item.x))
        && kept["y"].as_i64() == Some(i64::from(item.y))
        && float("z", item.z)
}

/// `items` as an upload record keeps MISSION_ITEM_INT, `seq` from 0.
pub fn wire_json(items: &[WireItem]) -> Value {
    let number = |value: f32| {
        if value.is_nan() {
            Value::Null
        } else {
            json!(f64::from(value))
        }
    };
    items
        .iter()
        .enumerate()
        .map(|(seq, item)| {
            json!({
                "seq": seq,
                "frame": item.frame as u32,
                "command": item.command as u32,
                "current": item.current,
                "autocontinue": item.autocontinue,
                "param1": number(item.params[0]),
                "param2": number(item.params[1]),
                "param3": number(item.params[2]),
                "param4": number(item.params[3]),
                "x": item.x,
                "y": item.y,
                "z": number(item.z),
            })
        })
        .collect()
}

/// Every item of `kept` is the item of `items` at its position, `seq` included.
pub fn same_items(kept: &Value, items: &[WireItem]) -> bool {
    let kept = kept.as_array().expect("a list of items");
    kept.len() == items.len()
        && kept
            .iter()
            .zip(items)
            .enumerate()
            .all(|(seq, (kept, item))| same_item(kept, item, seq))
}
