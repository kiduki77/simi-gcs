//! Patrol runs and their comparison (G6-16, spec MIS-42), through the routes: held sorties seeded in
//! the index, the archive and the derived cache, a plan card port and a route upload port a test
//! sets. Times are milliseconds after the arm; every sortie's FC boot epoch places FC boot
//! [`ARMED_FC`] at its arm.

mod support;

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{ArmedGuard, FleetSnapshot, Sysid, SystemClock, VehicleSnapshot, VehicleStates};
use ops_records::RecordOrigin;
use ops_records::archive_io::{
    ArchivedCamera, ContextPort, Firmware, FlownPlan, FlownPlanAnswer, FlownUpload, MissionItem,
    PlanSource,
};
use ops_records::cache::{CACHE_FILE, DerivedStep, Fill, Filler, SortieCache};
use ops_records::index::{
    self, Archive, ArchiveState, DeviceId, EndReason, Holding, IndexedSortie, SortieId,
    SortieIndexRow, SortieKey,
};
use ops_records::patrol_runs::{MapEntry, MapLap, PatrolUpload, PatrolUploads, RouteKey};
use ops_records::series::SeriesStep;
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Durability, Store, StoreError};
use support::captures::{ARMED_FC, Exif, MS, S, SortieDir, gps_stamp, jpeg};
use support::{ARMED_AT, DEVICE, PREFIX, sha_hex};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

/// The patrol route most tests fly, and a second one.
const R: &str = "0123456789abcdef0123456789abcdef";
const R2: &str = "fedcba9876543210fedcba9876543210";
/// Vehicle 4's companion.
const DEVICE_4: &str = "dx-00000000000000B4";
const T0: i64 = ARMED_AT;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const FLIGHT_MS: i64 = 600_000;

const WAYPOINT: u16 = 16;
const LOITER_TIME: u16 = 19;
const RETURN_TO_LAUNCH: u16 = 20;
const TAKEOFF: u16 = 22;
const DO_JUMP: u16 = 177;
const IMAGE_START_CAPTURE: u16 = 2000;

/// A sortie id of vehicle `sysid`, one per `n`.
fn sid(sysid: u8, n: u32) -> String {
    format!("{sysid}-20261208T{:02}{:02}00Z", 10 + n / 60, n % 60)
}

// --- routes as the vehicle is sent them ---------------------------------------------------------

#[derive(Clone, Copy)]
struct Point {
    id: &'static str,
    /// A `LOITER_TIME` after the waypoint.
    dwell: bool,
    /// A photo action after the waypoint.
    photo: bool,
}

const fn point(id: &'static str) -> Point {
    Point {
        id,
        dwell: false,
        photo: false,
    }
}

const fn dwelling(id: &'static str) -> Point {
    Point {
        id,
        dwell: true,
        photo: false,
    }
}

const fn photographing(id: &'static str) -> Point {
    Point {
        id,
        dwell: false,
        photo: true,
    }
}

#[derive(Clone, Copy)]
enum Form {
    Unrolled(u16),
    /// One lap and a `DO_JUMP` back with this repeat count, −1 for ever.
    Looped(i32),
}

/// The wire items one upload sent and its patrol map.
#[derive(Clone)]
struct Route {
    firmware: Firmware,
    items: Vec<MissionItem>,
    map: Vec<MapEntry>,
}

fn item(seq: usize, command: u16, params: [f64; 4]) -> MissionItem {
    MissionItem {
        seq: seq as u16,
        frame: 3,
        command,
        current: 0,
        autocontinue: 1,
        param1: params[0],
        param2: params[1],
        param3: params[2],
        param4: params[3],
        x: 375_000_000,
        y: 1_270_000_000,
        z: 20.0,
        mission_type: 0,
    }
}

/// Takeoff, the patrol, then return; ArduPilot's home first. A point is its waypoint, its photo
/// action, then its dwell.
fn route(firmware: Firmware, points: &[Point], form: Form) -> Route {
    let mut items = Vec::new();
    let mut map = Vec::new();
    if firmware == Firmware::Ardupilot {
        items.push(item(0, WAYPOINT, [0.0; 4]));
    }
    items.push(item(items.len(), TAKEOFF, [0.0; 4]));
    let push_lap = |items: &mut Vec<MissionItem>, map: &mut Vec<MapEntry>, lap: MapLap| {
        for point in points {
            let mut tagged = |items: &mut Vec<MissionItem>, command: u16, params: [f64; 4]| {
                map.push(MapEntry {
                    seq: items.len() as u32,
                    point_id: point.id.to_owned(),
                    lap,
                });
                items.push(item(items.len(), command, params));
            };
            tagged(items, WAYPOINT, [0.0; 4]);
            if point.photo {
                tagged(items, IMAGE_START_CAPTURE, [0.0, 0.0, 1.0, 0.0]);
            }
            if point.dwell {
                tagged(items, LOITER_TIME, [10.0, 0.0, 0.0, 0.0]);
            }
        }
    };
    match form {
        Form::Unrolled(laps) => {
            for n in 1..=laps {
                push_lap(&mut items, &mut map, MapLap::Lap { n });
            }
        }
        Form::Looped(repeat) => {
            let start = items.len();
            push_lap(&mut items, &mut map, MapLap::EveryLap);
            items.push(item(
                items.len(),
                DO_JUMP,
                [start as f64, f64::from(repeat), 0.0, 0.0],
            ));
        }
    }
    items.push(item(items.len(), RETURN_TO_LAUNCH, [0.0; 4]));
    Route {
        firmware,
        items,
        map,
    }
}

impl Route {
    /// The navigation seqs of `point` in `lap`.
    fn seqs(&self, point: &str, lap: MapLap) -> Vec<i64> {
        self.map
            .iter()
            .filter(|entry| entry.point_id == point && entry.lap == lap)
            .filter(|entry| self.items[entry.seq as usize].command <= 95)
            .map(|entry| i64::from(entry.seq))
            .collect()
    }

    fn nav(&self, point: &str, n: u16) -> Vec<i64> {
        self.seqs(point, MapLap::Lap { n })
    }

    fn every(&self, point: &str) -> Vec<i64> {
        self.seqs(point, MapLap::EveryLap)
    }

    fn takeoff(&self) -> i64 {
        i64::from(
            self.items
                .iter()
                .find(|item| item.command == TAKEOFF)
                .unwrap()
                .seq,
        )
    }
}

/// The route's points the default way: A dwells, B carries a photo action.
fn two_points() -> [Point; 2] {
    [dwelling("A"), photographing("B")]
}

// --- sorties ------------------------------------------------------------------------------------

/// One held sortie, built file by file.
struct Flight {
    device: &'static str,
    sortie: String,
    sysid: u8,
    armed_ms: i64,
    dir: SortieDir,
    holding: Holding,
    archive: ArchiveState,
    origin: RecordOrigin,
    shutters: u32,
}

fn fc(t_ms: i64) -> u64 {
    ARMED_FC + t_ms as u64 * MS
}

impl Flight {
    /// Vehicle 3, ten minutes, its channel window naming the boot epoch.
    fn new(sortie: &str, armed_ms: i64) -> Flight {
        let epoch = armed_ms * 1_000_000 - ARMED_FC as i64;
        Flight {
            device: DEVICE,
            sortie: sortie.to_owned(),
            sysid: 3,
            armed_ms,
            dir: SortieDir::new(Some(epoch), ARMED_FC, ARMED_FC + 600 * S),
            holding: Holding::All,
            archive: ArchiveState::Ok,
            origin: RecordOrigin::Real,
            shutters: 0,
        }
    }

    fn of_vehicle(mut self, device: &'static str, sysid: u8) -> Flight {
        self.device = device;
        self.sysid = sysid;
        self
    }

    /// No channel files at all, so no boot epoch. Call it before adding lines.
    fn without_channels(mut self) -> Flight {
        self.dir = SortieDir::default();
        self
    }

    /// A channel window whose boot epoch is null. Call it before adding lines.
    fn unanchored(mut self) -> Flight {
        self.dir = SortieDir::new(None, ARMED_FC, ARMED_FC + 600 * S);
        self
    }

    fn holding_some(mut self) -> Flight {
        self.holding = Holding::Some;
        self
    }

    fn utc_ns(&self, t_ms: i64) -> i64 {
        (self.armed_ms + t_ms) * 1_000_000
    }

    fn at_ms(&self, t_ms: i64) -> i64 {
        self.armed_ms + t_ms
    }

    fn fc_event(&mut self, t_ms: i64, name: &str, detail: Value) {
        let at = json!({"t_ns": fc(t_ms), "domain": "fc_boot", "method": "fc_arrival_bracketed", "sigma_ns": null});
        self.dir.event(i128::from(fc(t_ms)), name, at, detail);
    }

    fn utc_event(&mut self, t_ms: i64, name: &str, detail: Value) {
        let at = json!({"t_ns": self.utc_ns(t_ms), "domain": "gps_utc", "method": "fc_arrival_bracketed", "sigma_ns": 1_000_000});
        self.dir.event(i128::from(fc(t_ms)), name, at, detail);
    }

    /// MISSION_ITEM_REACHED of `seq`, stamped on the FC boot clock as the drone does.
    fn reach(mut self, t_ms: i64, seq: i64) -> Flight {
        self.fc_event(t_ms, "mission.item_reached", json!({"seq": seq}));
        self
    }

    /// MISSION_ITEM_REACHED stamped in GPS UTC.
    fn reach_utc(mut self, t_ms: i64, seq: i64) -> Flight {
        self.utc_event(t_ms, "mission.item_reached", json!({"seq": seq}));
        self
    }

    /// Each seq reached in turn, `step_ms` apart from `from_ms`.
    fn reaches(mut self, from_ms: i64, step_ms: i64, seqs: &[i64]) -> Flight {
        for (i, seq) in seqs.iter().enumerate() {
            self = self.reach(from_ms + i as i64 * step_ms, *seq);
        }
        self
    }

    fn mission_mode(mut self, t_ms: i64) -> Flight {
        self.fc_event(
            t_ms,
            "fc.mode_changed",
            json!({"previous": "loiter", "current": "auto_mission", "base_mode": 1, "custom_mode": 3}),
        );
        self
    }

    fn mission_mode_utc(mut self, t_ms: i64) -> Flight {
        self.utc_event(
            t_ms,
            "fc.mode_changed",
            json!({"previous": "loiter", "current": "auto_mission", "base_mode": 1, "custom_mode": 3}),
        );
        self
    }

    /// An event that is neither a reach nor a mode change, so the file is held and dated.
    fn message(mut self, t_ms: i64) -> Flight {
        self.fc_event(t_ms, "fc.message", json!({"severity": 6, "text": "ready"}));
        self
    }

    /// A `vehicle.status` sample in `mode`, on the window's clock.
    fn status(mut self, t_ms: i64, mode: &str) -> Flight {
        self.dir.sample(
            "vehicle.status",
            fc(t_ms),
            json!({"armed": true, "mode": mode}),
        );
        self
    }

    /// A MISSION_CURRENT sample.
    fn mission_current(mut self, t_ms: i64, seq: i64) -> Flight {
        self.dir
            .sample("mission.current", fc(t_ms), json!({"seq": seq}));
        self
    }

    /// A photo whose shutter is stamped in GPS UTC at `t_ms`.
    fn shot(mut self, t_ms: i64, path: &str) -> Flight {
        self.shutters += 1;
        let at = gps_stamp(self.utc_ns(t_ms), Some(MS));
        self.dir
            .shot(fc(t_ms), self.shutters, at, path, &Exif::exposure_only());
        self
    }

    /// A photo no shutter names, its EXIF as given.
    fn unshuttered(mut self, t_ms: i64, path: &str, exif: &Exif) -> Flight {
        self.dir
            .photo(i128::from(fc(t_ms)) + 1, path, None, jpeg(exif));
        self
    }

    fn key(&self) -> SortieKey {
        SortieKey {
            device: DeviceId::parse(self.device).unwrap(),
            sortie: SortieId::parse(&self.sortie).unwrap(),
        }
    }

    /// `device_id/sortie_id`.
    fn key_text(&self) -> String {
        format!("{}/{}", self.device, self.sortie)
    }

    fn indexed(&self) -> IndexedSortie {
        IndexedSortie {
            row: SortieIndexRow {
                key: self.key(),
                generation: NonZeroU64::new(1).unwrap(),
                origin: self.origin,
                sysid: Sysid::new(self.sysid),
                armed_at_ms: Some(self.armed_ms),
                disarmed_at_ms: Some(self.armed_ms + FLIGHT_MS),
                end: EndReason::Disarm,
                holding: self.holding,
                archive: self.archive,
            },
            files: self.dir.files(),
        }
    }

    /// The index's sha256 of the file at `path`.
    fn sha(&self, path: &str) -> String {
        sha_hex(&self.dir.contents()[path].1)
    }
}

// --- ports --------------------------------------------------------------------------------------

/// The plan card of each `(sysid, armed_at_ms)`, and every window it was asked about.
#[derive(Default)]
struct Cards {
    cards: Mutex<HashMap<(u8, i64), FlownUpload>>,
    asked: Mutex<Vec<(u8, i64)>>,
}

impl Cards {
    fn answer(&self, sysid: Sysid, armed: i64) -> FlownUpload {
        self.asked.lock().unwrap().push((sysid.get(), armed));
        self.cards
            .lock()
            .unwrap()
            .get(&(sysid.get(), armed))
            .cloned()
            .unwrap_or(FlownUpload {
                plan: FlownPlanAnswer::NoPlan,
                upload_id: None,
            })
    }

    fn asked(&self, flight: &Flight) -> bool {
        self.asked
            .lock()
            .unwrap()
            .contains(&(flight.sysid, flight.armed_ms))
    }
}

impl ContextPort for Cards {
    fn cameras(&self, _: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>> {
        Box::pin(async { None })
    }

    fn flown_plan(&self, sysid: Sysid, armed: i64, _: i64) -> BoxFuture<'_, FlownPlanAnswer> {
        let answer = self.answer(sysid, armed).plan;
        Box::pin(async move { answer })
    }

    fn flown_upload(&self, sysid: Sysid, armed: i64, _: i64) -> BoxFuture<'_, FlownUpload> {
        let answer = self.answer(sysid, armed);
        Box::pin(async move { answer })
    }
}

/// The patrol uploads of each route key.
#[derive(Default)]
struct Uploads {
    routes: Mutex<HashMap<String, Vec<PatrolUpload>>>,
}

impl PatrolUploads for Uploads {
    fn of_route(&self, key: RouteKey) -> BoxFuture<'_, Option<Vec<PatrolUpload>>> {
        let answer = self
            .routes
            .lock()
            .unwrap()
            .get(key.as_str())
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Some(answer) })
    }
}

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 1,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// No vehicle in the fleet, so the cache filler may run.
struct Grounded(watch::Sender<FleetSnapshot>);

impl VehicleStates for Grounded {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.0.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

// --- the GCS ------------------------------------------------------------------------------------

struct Rig {
    _dir: TempDir,
    store: Store,
    archive: Archive,
    filler: Filler,
    router: Router,
    cards: Arc<Cards>,
    uploads: Arc<Uploads>,
}

impl Rig {
    async fn new() -> Rig {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
            .await
            .unwrap();
        let archive = Archive::new(dir.path().join(index::ARCHIVE_DIR));
        let steps: Vec<Arc<dyn DerivedStep>> = vec![Arc::new(SeriesStep)];
        let cache = SortieCache::open(&dir.path().join(CACHE_FILE), &steps)
            .await
            .unwrap();
        let fleet = Arc::new(Grounded(watch::channel(FleetSnapshot::default()).0));
        let filler = Filler {
            cache: cache.clone(),
            index: store.clone(),
            archive: archive.clone(),
            guard: ArmedGuard::new(fleet, Arc::new(SystemClock)),
            registered: Arc::new(Vec::new),
            steps,
        };
        let cards = Arc::new(Cards::default());
        let uploads = Arc::new(Uploads::default());
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
            .nest(
                PREFIX,
                ops_records::patrol_routes(
                    store.clone(),
                    cache,
                    archive.clone(),
                    cards.clone(),
                    uploads.clone(),
                ),
            )
            .into_parts();
        Rig {
            _dir: dir,
            store,
            archive,
            filler,
            router,
            cards,
            uploads,
        }
    }

    /// An `uploaded` record of `key` on `sysid`, held from `finished_at_ms` until `until_ms`.
    fn upload(
        &self,
        key: &str,
        id: i64,
        sysid: u8,
        revision: u32,
        route: &Route,
        (finished_at_ms, until_ms): (i64, Option<i64>),
    ) -> PatrolUpload {
        let upload = PatrolUpload {
            id,
            sysid: Sysid::new(sysid).unwrap(),
            revision,
            finished_at_ms,
            until_ms,
            map: route.map.clone(),
        };
        let mut routes = self.uploads.routes.lock().unwrap();
        let uploads = routes.entry(key.to_owned()).or_default();
        uploads.push(upload.clone());
        uploads.sort_by_key(|upload| -upload.id);
        upload
    }

    /// The one upload most tests need: vehicle 3, an hour before `T0`, still on board.
    fn patrol(&self, route: &Route) -> PatrolUpload {
        self.upload(R, 10, 3, 1, route, (T0 - HOUR, None))
    }

    /// The plan card of `flight` names `upload`, of route `key`, which sent `route`.
    fn card(&self, flight: &Flight, key: &str, upload: &PatrolUpload, route: &Route) {
        self.card_answer(
            flight,
            FlownUpload {
                plan: FlownPlanAnswer::Flown(FlownPlan {
                    firmware: route.firmware,
                    uploaded_at_ms: upload.finished_at_ms,
                    source: Some(PlanSource {
                        library_key: key.to_owned(),
                        revision: upload.revision,
                    }),
                    items: route.items.clone(),
                }),
                upload_id: Some(upload.id),
            },
        );
    }

    fn card_answer(&self, flight: &Flight, answer: FlownUpload) {
        self.cards
            .cards
            .lock()
            .unwrap()
            .insert((flight.sysid, flight.armed_ms), answer);
    }

    /// Writes the flight's files into the archive and indexes it.
    async fn hold(&self, flight: &Flight) {
        let sortie = flight.indexed();
        flight.dir.write_to(
            &self
                .archive
                .generation_dir(&sortie.row.key, sortie.row.generation),
        );
        self.store
            .write(Durability::Normal, move |tx| {
                index::put(tx, &sortie, 0)?;
                Ok::<_, index::PutError>(())
            })
            .await
            .unwrap();
    }

    /// [`Rig::card`] of `R`, then [`Rig::hold`].
    async fn fly(&self, flight: &Flight, upload: &PatrolUpload, route: &Route) {
        self.card(flight, R, upload, route);
        self.hold(flight).await;
    }

    /// Where the archive keeps `path` of the flight.
    fn path(&self, flight: &Flight, path: &str) -> std::path::PathBuf {
        self.archive
            .generation_dir(&flight.key(), NonZeroU64::new(1).unwrap())
            .join(path)
    }

    async fn fill(&self) {
        assert!(
            matches!(
                self.filler.fill().await.unwrap(),
                Fill::Done { failed: 0, .. }
            ),
            "every sortie derives"
        );
    }

    async fn sql(&self, sql: String) {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(&sql)?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        let request = Request::get(format!("{PREFIX}{uri}"))
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 << 20)
            .await
            .unwrap();
        let value = serde_json::from_slice(&body).unwrap_or_else(|error| {
            panic!(
                "{uri} answered {status} with a body that is not JSON ({error}): {}",
                String::from_utf8_lossy(&body)
            )
        });
        (status, value)
    }

    async fn ok(&self, uri: &str) -> Value {
        let (status, body) = self.get(uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        body
    }

    async fn runs(&self, key: &str) -> Value {
        self.ok(&format!("/patrols/{key}/runs")).await
    }

    async fn run(&self, key: &str, flight: &Flight) -> Value {
        self.ok(&run_uri(key, flight)).await
    }

    async fn compare(&self, a: &Flight, b: &Flight) -> (StatusCode, Value) {
        self.get(&format!(
            "/patrols/{R}/compare?a={}&b={}",
            encode(&a.key_text()),
            encode(&b.key_text())
        ))
        .await
    }
}

fn run_uri(key: &str, flight: &Flight) -> String {
    format!("/patrols/{key}/runs/{}/{}", flight.device, flight.sortie)
}

fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// --- reading answers ----------------------------------------------------------------------------

/// `(point_id, lap, reached_at_ms)` of each visit, in time order.
fn visits(run: &Value) -> Vec<(String, u64, i64)> {
    let mut visits: Vec<(String, u64, i64)> = run["visits"]
        .as_array()
        .unwrap_or_else(|| panic!("visits in {run}"))
        .iter()
        .map(|visit| {
            (
                visit["point_id"].as_str().unwrap().to_owned(),
                visit["lap"].as_u64().unwrap(),
                visit["reached_at_ms"].as_i64().unwrap(),
            )
        })
        .collect();
    visits.sort_by(|a, b| (a.2, &a.0, a.1).cmp(&(b.2, &b.0, b.1)));
    visits
}

/// `(point_id, lap)` of each miss, sorted.
fn missed(run: &Value) -> Vec<(String, u64)> {
    let mut missed: Vec<(String, u64)> = run["missed"]
        .as_array()
        .unwrap_or_else(|| panic!("missed in {run}"))
        .iter()
        .map(|miss| {
            (
                miss["point_id"].as_str().unwrap().to_owned(),
                miss["lap"].as_u64().unwrap(),
            )
        })
        .collect();
    missed.sort();
    missed
}

fn pairs(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
    let mut pairs: Vec<(String, u64)> = pairs
        .iter()
        .map(|(point, lap)| ((*point).to_owned(), *lap))
        .collect();
    pairs.sort();
    pairs
}

fn visited(at: &[(&str, u64, i64)]) -> Vec<(String, u64, i64)> {
    at.iter()
        .map(|(point, lap, ms)| ((*point).to_owned(), *lap, *ms))
        .collect()
}

/// The visit of `point` in `lap`.
fn visit<'a>(run: &'a Value, point: &str, lap: u64) -> &'a Value {
    run["visits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|visit| visit["point_id"] == point && visit["lap"] == lap)
        .unwrap_or_else(|| panic!("a visit of ({point}, {lap}) in {run}"))
}

fn paths(photos: &Value) -> Vec<String> {
    let mut paths: Vec<String> = photos
        .as_array()
        .unwrap_or_else(|| panic!("a photo list, not {photos}"))
        .iter()
        .map(|photo| photo["path"].as_str().unwrap().to_owned())
        .collect();
    paths.sort();
    paths
}

/// Every photo path any visit of the run pairs.
fn paired(run: &Value) -> Vec<String> {
    let mut all: Vec<String> = run["visits"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|visit| paths(&visit["photos"]))
        .collect();
    all.sort();
    all
}

fn verdict(run: &Value) -> &str {
    run["summary"]["verdict"]["state"]
        .as_str()
        .unwrap_or_else(|| panic!("a verdict in {run}"))
}

/// The `device_id/sortie_id` of each run of a page, in order.
fn listed(page: &Value) -> Vec<String> {
    page["runs"]
        .as_array()
        .unwrap_or_else(|| panic!("runs in {page}"))
        .iter()
        .map(|run| {
            format!(
                "{}/{}",
                run["sortie"]["device_id"].as_str().unwrap(),
                run["sortie"]["sortie_id"].as_str().unwrap()
            )
        })
        .collect()
}

/// The page's summary of `flight`.
fn summary_of<'a>(page: &'a Value, flight: &Flight) -> &'a Value {
    page["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| {
            run["sortie"]["device_id"] == flight.device
                && run["sortie"]["sortie_id"] == *flight.sortie
        })
        .unwrap_or_else(|| panic!("{} listed in {page}", flight.key_text()))
}

/// The run lists nothing visited and nothing missed.
fn claims_nothing(run: &Value) {
    assert_eq!(run["visits"], json!([]), "no visit claimed: {run}");
    assert_eq!(run["missed"], json!([]), "no miss claimed: {run}");
    assert_eq!(run["summary"]["visited"], 0, "{run}");
    assert_eq!(run["summary"]["missed"], 0, "{run}");
}

// --- P1-P8, P19: visits from reaches ------------------------------------------------------------

#[tokio::test]
async fn visits_from_item_reached() {
    let rig = Rig::new().await;
    let r = route(Firmware::Ardupilot, &two_points(), Form::Unrolled(2));
    assert_eq!(
        r.nav("A", 1),
        [2, 3],
        "ArduPilot's patrol starts after home and takeoff"
    );
    let upload = rig.patrol(&r);
    let flight = Flight::new(&sid(3, 1), T0)
        .mission_mode(1_000)
        .reach(5_000, r.takeoff())
        .reaches(10_000, 10_000, &[2, 3, 4, 6, 7, 8]);
    rig.fly(&flight, &upload, &r).await;
    rig.fill().await;

    let run = rig.run(R, &flight).await;
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(
        visits(&run),
        visited(&[
            ("A", 1, flight.at_ms(10_000)),
            ("B", 1, flight.at_ms(30_000)),
            ("A", 2, flight.at_ms(40_000)),
            ("B", 2, flight.at_ms(60_000)),
        ]),
        "a point's visit is the first reach of its items in that lap"
    );
    assert_eq!(missed(&run), pairs(&[]));
    assert_eq!(run["laps_planned"], 2, "the highest lap the map names");
    assert_eq!(run["route_key"], R);
    assert_eq!(run["photos"], "complete");
    assert_eq!(run["unplaced_photos"], json!([]));
    assert_eq!(
        run["summary"],
        json!({
            "sortie": {"device_id": DEVICE, "sortie_id": flight.sortie},
            "sysid": 3,
            "origin": "real",
            "upload_id": 10,
            "revision": 1,
            "started_at_ms": T0,
            "duration_s": 600.0,
            "verdict": {"state": "judged"},
            "visited": 4,
            "missed": 0,
        })
    );

    let page = rig.runs(R).await;
    assert_eq!(page["runs"], json!([run["summary"]]), "{page}");
    assert_eq!(page["unresolved"], 0);
}

#[tokio::test]
async fn seq_follows_the_map_per_firmware() {
    let rig = Rig::new().await;
    let r = route(Firmware::Px4, &two_points(), Form::Unrolled(2));
    assert_eq!(
        r.nav("A", 1),
        [1, 2],
        "PX4's patrol starts right after takeoff"
    );
    assert_eq!(
        r.nav("B", 1),
        [3],
        "B's photo action is mapped but not a navigation item"
    );
    let upload = rig.patrol(&r);
    let flight = Flight::new(&sid(3, 1), T0)
        .mission_mode(1_000)
        .reach(5_000, r.takeoff())
        .reaches(10_000, 10_000, &[1, 2, 3, 5, 6, 7])
        .reach(61_000, 7)
        .reach(70_000, 42);
    rig.fly(&flight, &upload, &r).await;
    rig.fill().await;

    let run = rig.run(R, &flight).await;
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(
        visits(&run),
        visited(&[
            ("A", 1, flight.at_ms(10_000)),
            ("B", 1, flight.at_ms(30_000)),
            ("A", 2, flight.at_ms(40_000)),
            ("B", 2, flight.at_ms(60_000)),
        ]),
        "PX4's seqs map from 0; a reach outside the map is ignored"
    );
    assert_eq!(
        missed(&run),
        pairs(&[]),
        "photo actions report no arrival and are never missed"
    );
}

#[tokio::test]
async fn missed_points_listed() {
    let rig = Rig::new().await;
    let r = route(Firmware::Ardupilot, &two_points(), Form::Unrolled(2));
    let upload = rig.patrol(&r);
    let flight = Flight::new(&sid(3, 1), T0)
        .mission_mode(1_000)
        .reach(5_000, r.takeoff())
        .reaches(10_000, 10_000, &[2, 3, 4, 6, 7]);
    rig.fly(&flight, &upload, &r).await;
    rig.fill().await;

    let run = rig.run(R, &flight).await;
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(missed(&run), pairs(&[("B", 2)]), "lap 2 was cut after A");
    assert_eq!(
        visits(&run),
        visited(&[
            ("A", 1, flight.at_ms(10_000)),
            ("B", 1, flight.at_ms(30_000)),
            ("A", 2, flight.at_ms(40_000)),
        ])
    );
    assert_eq!(run["summary"]["visited"], 3);
    assert_eq!(run["summary"]["missed"], 1);

    let listed = rig.runs(R).await;
    let summary = summary_of(&listed, &flight);
    assert_eq!(summary["visited"], 3, "{listed}");
    assert_eq!(summary["missed"], 1, "{listed}");
}

#[tokio::test]
async fn looped_laps_counted_by_reach_order() {
    let rig = Rig::new().await;
    let r = route(
        Firmware::Ardupilot,
        &[point("A"), point("B")],
        Form::Looped(2),
    );
    let (a, b) = (r.every("A")[0], r.every("B")[0]);
    let upload = rig.patrol(&r);
    let flight = Flight::new(&sid(3, 1), T0)
        .mission_mode(1_000)
        .reach(5_000, r.takeoff())
        .reaches(10_000, 10_000, &[a, b, a, b]);
    rig.fly(&flight, &upload, &r).await;
    rig.fill().await;

    let run = rig.run(R, &flight).await;
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(
        visits(&run),
        visited(&[
            ("A", 1, flight.at_ms(10_000)),
            ("B", 1, flight.at_ms(20_000)),
            ("A", 2, flight.at_ms(30_000)),
            ("B", 2, flight.at_ms(40_000)),
        ]),
        "the k-th arrival at a point is lap k"
    );
    assert_eq!(run["laps_planned"], 3, "DO_JUMP repeat 2 flies three laps");
    assert_eq!(
        missed(&run),
        pairs(&[("A", 3), ("B", 3)]),
        "a lap never started is missed"
    );
}

#[tokio::test]
async fn until_stopped_counts_started_laps() {
    let rig = Rig::new().await;
    let r = route(
        Firmware::Ardupilot,
        &[point("A"), point("B")],
        Form::Looped(-1),
    );
    let (a, b) = (r.every("A")[0], r.every("B")[0]);
    let upload = rig.patrol(&r);
    let flight = Flight::new(&sid(3, 1), T0)
        .mission_mode(1_000)
        .reach(5_000, r.takeoff())
        .reaches(10_000, 10_000, &[a, b, a, b, a, b, a]);
    rig.fly(&flight, &upload, &r).await;
    rig.fill().await;

    let run = rig.run(R, &flight).await;
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(
        run["laps_planned"],
        Value::Null,
        "a loop until stopped plans no count"
    );
    assert_eq!(visits(&run).len(), 7, "{run}");
    assert_eq!(
        visit(&run, "A", 4)["reached_at_ms"],
        flight.at_ms(70_000),
        "{run}"
    );
    assert_eq!(
        missed(&run),
        pairs(&[("B", 4)]),
        "only the lap it started and left is missed"
    );
}

#[tokio::test]
async fn single_nav_loop_is_uncountable() {
    let rig = Rig::new().await;
    let bare = route(Firmware::Ardupilot, &[point("A")], Form::Looped(2));
    let shooting = route(Firmware::Ardupilot, &[photographing("A")], Form::Looped(2));
    assert_eq!(shooting.map.len(), 2, "the photo action is mapped too");
    let (bare_upload, shooting_upload) = (
        rig.upload(R, 10, 3, 1, &bare, (T0 - HOUR, None)),
        rig.upload(R2, 20, 3, 1, &shooting, (T0 - HOUR, None)),
    );
    let a = bare.every("A")[0];
    let first = Flight::new(&sid(3, 1), T0)
        .mission_mode(1_000)
        .reach(5_000, bare.takeoff())
        .reaches(10_000, 10_000, &[a, a, a]);
    let second = Flight::new(&sid(3, 2), T0 + HOUR)
        .mission_mode(1_000)
        .reach(5_000, shooting.takeoff())
        .reaches(10_000, 10_000, &[a, a, a]);
    rig.fly(&first, &bare_upload, &bare).await;
    rig.card(&second, R2, &shooting_upload, &shooting);
    rig.hold(&second).await;
    rig.fill().await;

    for (key, flight) in [(R, &first), (R2, &second)] {
        let run = rig.run(key, flight).await;
        assert_eq!(
            verdict(&run),
            "laps_uncountable",
            "one navigation item per lap: arrivals fold into one ({run})"
        );
        claims_nothing(&run);
        let page = rig.runs(key).await;
        assert_eq!(
            summary_of(&page, flight)["verdict"]["state"],
            "laps_uncountable",
            "{page}"
        );
    }
}

#[tokio::test]
async fn unjudged_run_claims_nothing() {
    let rig = Rig::new().await;
    let r = route(Firmware::Ardupilot, &two_points(), Form::Unrolled(1));
    let upload = rig.patrol(&r);
    let no_events = Flight::new(&sid(3, 1), T0).status(1_000, "auto_mission");
    rig.fly(&no_events, &upload, &r).await;
    rig.fill().await;
    let underived = Flight::new(&sid(3, 2), T0 + HOUR)
        .mission_mode(1_000)
        .reaches(10_000, 10_000, &[2, 3, 4]);
    rig.fly(&underived, &upload, &r).await;

    let missing = rig.run(R, &no_events).await;
    assert_eq!(verdict(&missing), "events_missing", "{missing}");
    claims_nothing(&missing);
    let not_ready = rig.run(R, &underived).await;
    assert_eq!(verdict(&not_ready), "not_ready", "{not_ready}");
    claims_nothing(&not_ready);

    let page = rig.runs(R).await;
    assert_eq!(
        listed(&page),
        [underived.key_text(), no_events.key_text()],
        "both are runs, newest first"
    );
    assert_eq!(
        summary_of(&page, &no_events)["verdict"]["state"],
        "events_missing"
    );
    assert_eq!(
        summary_of(&page, &underived)["verdict"]["state"],
        "not_ready"
    );
}

#[tokio::test]
async fn resumed_sortie_counts_from_its_first_item() {
    let rig = Rig::new().await;
    let r = route(Firmware::Ardupilot, &two_points(), Form::Unrolled(2));
    let upload = rig.patrol(&r);
    let resumed = Flight::new(&sid(3, 1), T0)
        .mission_current(1_000, 0)
        .mission_mode(2_000)
        .mission_current(3_000, 2)
        .mission_current(5_000, 4)
        .reaches(10_000, 10_000, &[4, 6, 7, 8])
        .mission_current(15_000, 6)
        .mission_current(35_000, 8);
    let never_reached = Flight::new(&sid(3, 2), T0 + HOUR).mission_mode(2_000);
    rig.fly(&resumed, &upload, &r).await;
    rig.fly(&never_reached, &upload, &r).await;
    rig.fill().await;

    let run = rig.run(R, &resumed).await;
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(
        visits(&run),
        visited(&[
            ("B", 1, resumed.at_ms(10_000)),
            ("A", 2, resumed.at_ms(20_000)),
            ("B", 2, resumed.at_ms(40_000)),
        ])
    );
    assert_eq!(
        missed(&run),
        pairs(&[]),
        "A in lap 1 lies before the first reach: neither visited nor missed, whatever \
         MISSION_CURRENT went through"
    );

    let run = rig.run(R, &never_reached).await;
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(run["visits"], json!([]));
    assert_eq!(
        missed(&run),
        pairs(&[("A", 1), ("B", 1), ("A", 2), ("B", 2)]),
        "a mission flown with no reach misses every point"
    );
}

#[tokio::test]
async fn resumed_loop_is_uncountable() {
    let rig = Rig::new().await;
    let r = route(
        Firmware::Ardupilot,
        &[point("A"), point("B")],
        Form::Looped(2),
    );
    let (a, b) = (r.every("A")[0], r.every("B")[0]);
    let upload = rig.patrol(&r);
    let flight =
        Flight::new(&sid(3, 1), T0)
            .mission_mode(1_000)
            .reaches(10_000, 10_000, &[b, a, b]);
    rig.fly(&flight, &upload, &r).await;
    rig.fill().await;

    let run = rig.run(R, &flight).await;
    assert_eq!(
        verdict(&run),
        "laps_uncountable",
        "a loop resumed past its first point cannot number its laps ({run})"
    );
    claims_nothing(&run);
}

// --- P9-P11: photos -----------------------------------------------------------------------------

/// PX4, one lap: A dwells, B does not.
fn photo_route() -> Route {
    route(
        Firmware::Px4,
        &[dwelling("A"), point("B")],
        Form::Unrolled(1),
    )
}

/// Through [`photo_route`]: takeoff at 2 s, A at 10 s, A's dwell ends at 20 s, B at 22 s.
fn photo_flight(sortie: &str, armed_ms: i64) -> Flight {
    Flight::new(sortie, armed_ms)
        .mission_mode(1_000)
        .reach(2_000, 0)
        .reach(10_000, 1)
        .reach(20_000, 2)
        .reach(22_000, 3)
}

#[tokio::test]
async fn photos_paired_by_point_id() {
    let rig = Rig::new().await;
    let r = photo_route();
    let upload = rig.patrol(&r);
    let flight = photo_flight(&sid(3, 1), T0)
        .shot(15_000, "photos/0001.jpg")
        .shot(22_000, "photos/0002.jpg")
        .shot(23_000, "photos/0003.jpg")
        .shot(26_000, "photos/0004.jpg");
    rig.fly(&flight, &upload, &r).await;
    rig.fill().await;

    let run = rig.run(R, &flight).await;
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(run["photos"], "complete");
    assert_eq!(
        visit(&run, "A", 1)["photos"],
        json!([{
            "path": "photos/0001.jpg",
            "sha256": flight.sha("photos/0001.jpg"),
            "taken_at_ms": flight.at_ms(15_000),
            "clock": "gnss_pps",
        }]),
        "a photo inside A's dwell"
    );
    assert_eq!(
        paths(&visit(&run, "B", 1)["photos"]),
        ["photos/0002.jpg", "photos/0003.jpg"],
        "B's window opens at its arrival, so a photo exactly then is B's, as is one a second later"
    );
    assert_eq!(
        paths(&run["unplaced_photos"]),
        ["photos/0004.jpg"],
        "four seconds after B with no later arrival lies past B's window"
    );
    assert_eq!(run["unplaced_photos"][0]["clock"], "gnss_pps");
}

#[tokio::test]
async fn camera_clock_photo_is_unplaced() {
    let rig = Rig::new().await;
    let r = photo_route();
    let upload = rig.patrol(&r);
    let flight = photo_flight(&sid(3, 1), T0);
    let exif = Exif::taken_at(flight.utc_ns(15_000), 9, true);
    let flight = flight
        .unshuttered(15_000, "photos/camera.jpg", &exif)
        .unshuttered(16_000, "photos/untimed.jpg", &Exif::exposure_only());
    rig.fly(&flight, &upload, &r).await;
    rig.fill().await;

    let run = rig.run(R, &flight).await;
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(paired(&run), Vec::<String>::new(), "{run}");
    let mut unplaced = run["unplaced_photos"].as_array().unwrap().clone();
    unplaced.sort_by_key(|photo| photo["path"].as_str().unwrap().to_owned());
    assert_eq!(
        unplaced,
        [
            json!({
                "path": "photos/camera.jpg",
                "sha256": flight.sha("photos/camera.jpg"),
                "taken_at_ms": flight.at_ms(15_000),
                "clock": "exif_clock",
            }),
            json!({
                "path": "photos/untimed.jpg",
                "sha256": flight.sha("photos/untimed.jpg"),
                "taken_at_ms": null,
                "clock": null,
            }),
        ],
        "the camera's own clock never pairs, even inside A's dwell"
    );
}

#[tokio::test]
async fn photo_state_is_never_silent() {
    let rig = Rig::new().await;
    let r = photo_route();
    let upload = rig.patrol(&r);
    let shots = |flight: Flight| {
        flight
            .shot(15_000, "photos/0001.jpg")
            .shot(23_000, "photos/0002.jpg")
    };
    let some = shots(photo_flight(&sid(3, 1), T0)).holding_some();
    let unreadable = shots(photo_flight(&sid(3, 2), T0 + HOUR));
    let undated_unreadable = shots(
        Flight::new(&sid(3, 3), T0 + 2 * HOUR)
            .without_channels()
            .mission_mode_utc(1_000)
            .reach_utc(10_000, 1)
            .reach_utc(20_000, 2)
            .reach_utc(22_000, 3),
    );
    let missing = shots(photo_flight(&sid(3, 4), T0 + 3 * HOUR));
    let mismatched = shots(photo_flight(&sid(3, 5), T0 + 4 * HOUR));
    for flight in [
        &some,
        &unreadable,
        &undated_unreadable,
        &missing,
        &mismatched,
    ] {
        rig.fly(flight, &upload, &r).await;
    }
    rig.fill().await;

    let run = rig.run(R, &some).await;
    assert_eq!(run["photos"], "partial", "a sortie held in part: {run}");
    assert_eq!(verdict(&run), "judged", "{run}");
    assert_eq!(
        paths(&visit(&run, "A", 1)["photos"]),
        ["photos/0001.jpg"],
        "a photo it holds still pairs"
    );

    std::fs::remove_file(rig.path(&unreadable, "events.jsonl")).unwrap();
    let run = rig.run(R, &unreadable).await;
    assert_eq!(
        run["photos"], "unavailable",
        "the join cannot read the shutter log: {run}"
    );
    assert_eq!(
        verdict(&run),
        "judged",
        "the derived reaches still read: {run}"
    );
    assert_eq!(paired(&run), Vec::<String>::new());
    assert_eq!(run["unplaced_photos"], json!([]));

    std::fs::remove_file(rig.path(&undated_unreadable, "events.jsonl")).unwrap();
    let run = rig.run(R, &undated_unreadable).await;
    assert_eq!(
        verdict(&run),
        "events_missing",
        "without a boot epoch the events must be read to date them, and they cannot be: {run}"
    );
    claims_nothing(&run);
    assert_eq!(run["photos"], "unavailable", "{run}");

    std::fs::remove_file(rig.path(&missing, "photos/0002.jpg")).unwrap();
    rig.sql(format!(
        "UPDATE sorties SET archive_state = 'files_missing' WHERE sortie_id = '{}'",
        missing.sortie
    ))
    .await;
    let run = rig.run(R, &missing).await;
    assert_eq!(run["photos"], "partial", "files missing: {run}");
    assert!(
        !paired(&run).contains(&"photos/0002.jpg".to_owned()),
        "a photo whose file is gone is never paired: {run}"
    );

    std::fs::write(rig.path(&mismatched, "photos/0001.jpg"), b"other bytes").unwrap();
    rig.sql(format!(
        "UPDATE sorties SET archive_state = 'hash_mismatch' WHERE sortie_id = '{}'",
        mismatched.sortie
    ))
    .await;
    let run = rig.run(R, &mismatched).await;
    assert_eq!(run["photos"], "partial", "a file not as indexed: {run}");
}

// --- P12-P14, P18: which sorties are runs --------------------------------------------------------

#[tokio::test]
async fn runs_follow_the_plan_card_upload() {
    let rig = Rig::new().await;
    let r = route(Firmware::Ardupilot, &two_points(), Form::Unrolled(1));
    let other = route(Firmware::Ardupilot, &[point("Z")], Form::Unrolled(1));
    // Vehicle 3: R (10), a failed upload that left it (11), S (12) at +2 h, R again (13) at
    // +3 h, then a clear at +5 h. Vehicle 4 holds R (15) from +1 h.
    let ten = rig.upload(R, 10, 3, 1, &r, (T0, Some(T0 + 2 * HOUR)));
    let thirteen = rig.upload(R, 13, 3, 2, &r, (T0 + 3 * HOUR, Some(T0 + 5 * HOUR)));
    let fifteen = rig.upload(R, 15, 4, 1, &r, (T0 + HOUR, None));
    let s = rig.upload(R2, 12, 3, 1, &other, (T0 + 2 * HOUR, Some(T0 + 3 * HOUR)));

    let at_finish = Flight::new(&sid(3, 1), T0);
    let foreign_card = Flight::new(&sid(3, 2), T0 + HOUR);
    let on_s = Flight::new(&sid(3, 3), T0 + 2 * HOUR);
    let again = Flight::new(&sid(3, 4), T0 + 4 * HOUR);
    let after_clear = Flight::new(&sid(3, 5), T0 + 6 * HOUR);
    let four_early = Flight::new(&sid(4, 1), T0 + HOUR / 2).of_vehicle(DEVICE_4, 4);
    let four = Flight::new(&sid(4, 2), T0 + 7 * HOUR).of_vehicle(DEVICE_4, 4);

    rig.card(&at_finish, R, &ten, &r);
    rig.card_answer(
        &foreign_card,
        FlownUpload {
            plan: FlownPlanAnswer::Flown(FlownPlan {
                firmware: Firmware::Ardupilot,
                uploaded_at_ms: T0 + HOUR / 2,
                source: None,
                items: other.items.clone(),
            }),
            upload_id: Some(99),
        },
    );
    rig.card(&on_s, R2, &s, &other);
    rig.card(&again, R, &thirteen, &r);
    rig.card(&after_clear, R, &thirteen, &r);
    rig.card(&four_early, R, &fifteen, &r);
    rig.card(&four, R, &fifteen, &r);
    for flight in [
        &at_finish,
        &foreign_card,
        &on_s,
        &again,
        &after_clear,
        &four_early,
        &four,
    ] {
        rig.hold(flight).await;
    }

    let page = rig.runs(R).await;
    assert_eq!(
        listed(&page),
        [four.key_text(), again.key_text(), at_finish.key_text()],
        "the sorties whose plan card names an upload of R, newest first"
    );
    let ids: Vec<(i64, u64)> = page["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| {
            (
                run["upload_id"].as_i64().unwrap(),
                run["revision"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ids,
        [(15, 1), (13, 2), (10, 1)],
        "each the plan card's upload: {page}"
    );
    assert_eq!(page["unresolved"], 0, "{page}");
    assert_eq!(summary_of(&page, &four)["sysid"], 4);

    for flight in [&at_finish, &foreign_card, &again, &four] {
        assert!(
            rig.cards.asked(flight),
            "{} is armed while R was on board",
            flight.key_text()
        );
    }
    for (flight, why) in [
        (&on_s, "armed when S replaced R"),
        (&after_clear, "armed after the clear"),
        (&four_early, "armed before vehicle 4 held R"),
    ] {
        assert!(
            !rig.cards.asked(flight),
            "{} is not asked: {why}",
            flight.key_text()
        );
    }
}

#[tokio::test]
async fn unresolved_sortie_is_counted() {
    let rig = Rig::new().await;
    let r = route(Firmware::Ardupilot, &two_points(), Form::Unrolled(1));
    let upload = rig.patrol(&r);
    let known = Flight::new(&sid(3, 1), T0);
    let unknown = Flight::new(&sid(3, 2), T0 + HOUR);
    rig.fly(&known, &upload, &r).await;
    rig.card_answer(
        &unknown,
        FlownUpload {
            plan: FlownPlanAnswer::Unavailable,
            upload_id: None,
        },
    );
    rig.hold(&unknown).await;

    let page = rig.runs(R).await;
    assert_eq!(listed(&page), [known.key_text()], "{page}");
    assert_eq!(
        page["unresolved"], 1,
        "the walked candidate whose plan card cannot be read: {page}"
    );
}

#[tokio::test]
async fn only_own_flown_patrols_are_runs() {
    let rig = Rig::new().await;
    let r = route(Firmware::Ardupilot, &two_points(), Form::Unrolled(1));
    let other = route(Firmware::Ardupilot, &[point("Z")], Form::Unrolled(1));
    let upload = rig.patrol(&r);
    let elsewhere = rig.upload(R2, 20, 3, 1, &other, (T0 - HOUR, None));

    let run = Flight::new(&sid(3, 1), T0)
        .mission_mode(1_000)
        .reaches(10_000, 10_000, &[2, 3, 4]);
    let imported = Flight::new(&sid(3, 2), T0 + HOUR)
        .mission_mode(1_000)
        .reaches(10_000, 10_000, &[2, 3, 4]);
    let not_flown = Flight::new(&sid(3, 3), T0 + 2 * HOUR)
        .message(1_000)
        .status(1_000, "position");
    let unknown_flown = Flight::new(&sid(3, 4), T0 + 3 * HOUR).message(1_000);
    let other_route = Flight::new(&sid(3, 5), T0 + 4 * HOUR)
        .mission_mode(1_000)
        .reaches(10_000, 10_000, &[2]);
    for flight in [&run, &imported, &not_flown, &unknown_flown] {
        rig.fly(flight, &upload, &r).await;
    }
    rig.card(&other_route, R2, &elsewhere, &other);
    rig.hold(&other_route).await;
    rig.sql(format!(
        "INSERT INTO sortie_context (device_id, sortie_id, generation, signer_fingerprint, trust,
             archive_sha256, sortie_json, imported_at_ms)
         VALUES ('{DEVICE}', '{}', 1, '{}', 'accepted', '{}',
             '{{\"context\": {{\"flown_plan\": {{\"status\": \"unavailable\"}}}}}}', 0)",
        imported.sortie,
        "a".repeat(64),
        "b".repeat(64)
    ))
    .await;
    rig.fill().await;

    let page = rig.runs(R).await;
    assert_eq!(listed(&page), [run.key_text()], "{page}");

    for (flight, why) in [
        (&imported, "imported from another archive"),
        (&not_flown, "its dated events say it flew no mission"),
        (&unknown_flown, "its dated events never show a mission"),
        (&other_route, "it flew another route"),
    ] {
        let (status, body) = rig.get(&run_uri(R, flight)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{why}: {body}");
        assert_eq!(body["code"], "patrol_run_not_found", "{why}: {body}");
        assert_eq!(
            body["params"],
            json!({"device_id": flight.device, "sortie_id": flight.sortie}),
            "{why}"
        );
    }

    let unheld = Flight::new(&sid(3, 9), T0 + 5 * HOUR);
    let (status, body) = rig.get(&run_uri(R, &unheld)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "sortie_not_held", "{body}");
}

#[tokio::test]
async fn undated_events_claim_nothing() {
    let rig = Rig::new().await;
    let r = route(Firmware::Ardupilot, &two_points(), Form::Unrolled(1));
    let upload = rig.patrol(&r);
    let channels_not_held = Flight::new(&sid(3, 1), T0)
        .without_channels()
        .holding_some()
        .mission_mode(1_000)
        .reaches(10_000, 10_000, &[2, 3, 4]);
    let unanchored = Flight::new(&sid(3, 2), T0 + HOUR)
        .unanchored()
        .mission_mode(1_000)
        .reaches(10_000, 10_000, &[2, 3, 4]);
    let undatable_status = Flight::new(&sid(3, 3), T0 + 2 * HOUR)
        .unanchored()
        .status(1_000, "auto_mission")
        .mission_mode(1_000)
        .reaches(10_000, 10_000, &[2, 3, 4]);
    let utc_only = Flight::new(&sid(3, 4), T0 + 3 * HOUR)
        .without_channels()
        .mission_mode_utc(1_000)
        .reach_utc(10_000, 2)
        .reach_utc(20_000, 3)
        .reach_utc(30_000, 4);
    for flight in [
        &channels_not_held,
        &unanchored,
        &undatable_status,
        &utc_only,
    ] {
        rig.fly(flight, &upload, &r).await;
    }
    rig.fill().await;

    for (flight, why) in [
        (&channels_not_held, "the channels are not held"),
        (&unanchored, "the window names no boot epoch"),
        (
            &undatable_status,
            "the status channel cannot be dated either",
        ),
    ] {
        let run = rig.run(R, flight).await;
        assert_eq!(verdict(&run), "events_undated", "{why}: {run}");
        claims_nothing(&run);
    }
    let page = rig.runs(R).await;
    assert_eq!(
        listed(&page),
        [
            utc_only.key_text(),
            undatable_status.key_text(),
            unanchored.key_text(),
            channels_not_held.key_text(),
        ],
        "an undated sortie is listed whatever its undated files say about the mission: {page}"
    );

    let run = rig.run(R, &utc_only).await;
    assert_eq!(
        verdict(&run),
        "judged",
        "events in GPS UTC need no epoch: {run}"
    );
    assert_eq!(
        visits(&run),
        visited(&[
            ("A", 1, utc_only.at_ms(10_000)),
            ("B", 1, utc_only.at_ms(30_000)),
        ])
    );
    assert_eq!(missed(&run), pairs(&[]));
}

// --- P15, P16: compare and errors ---------------------------------------------------------------

#[tokio::test]
async fn compare_pairs_by_point_id() {
    let rig = Rig::new().await;
    let first = route(Firmware::Px4, &[point("A"), point("B")], Form::Unrolled(1));
    let second = route(Firmware::Px4, &[point("B"), point("C")], Form::Unrolled(1));
    let other = route(Firmware::Px4, &[point("Z")], Form::Unrolled(1));
    let revision_1 = rig.upload(R, 10, 3, 1, &first, (T0 - HOUR, Some(T0 + HOUR)));
    let revision_2 = rig.upload(R, 11, 3, 2, &second, (T0 + HOUR, None));
    let elsewhere = rig.upload(R2, 20, 4, 1, &other, (T0 - HOUR, None));

    let a = Flight::new(&sid(3, 1), T0)
        .mission_mode(1_000)
        .reaches(10_000, 10_000, &[0, 1, 2]);
    let b = Flight::new(&sid(3, 2), T0 + 2 * HOUR)
        .mission_mode(1_000)
        .reaches(10_000, 10_000, &[0, 1]);
    let unjudged = Flight::new(&sid(3, 3), T0 + 3 * HOUR);
    let not_a_run = Flight::new(&sid(4, 1), T0 + 3 * HOUR).of_vehicle(DEVICE_4, 4);
    rig.fly(&a, &revision_1, &first).await;
    rig.fly(&b, &revision_2, &second).await;
    rig.fly(&unjudged, &revision_2, &second).await;
    rig.card(&not_a_run, R2, &elsewhere, &other);
    rig.hold(&not_a_run).await;
    rig.fill().await;

    let (status, compared) = rig.compare(&a, &b).await;
    assert_eq!(status, StatusCode::OK, "{compared}");
    assert_eq!(compared["route_key"], R);
    assert_eq!(compared["a"]["sortie"]["sortie_id"], *a.sortie);
    assert_eq!(compared["b"]["sortie"]["sortie_id"], *b.sortie);
    assert_eq!(compared["a"]["revision"], 1);
    assert_eq!(compared["b"]["revision"], 2);
    assert_eq!(compared["a_photos"], "complete");
    assert_eq!(compared["b_photos"], "complete");
    let point_ids: Vec<&str> = compared["points"]
        .as_array()
        .unwrap()
        .iter()
        .map(|point| point["point_id"].as_str().unwrap())
        .collect();
    assert_eq!(point_ids, ["A", "B", "C"], "first seen, a's points first");
    let side = |point: usize, side: &str| compared["points"][point][side].clone();
    let judged = |flight: &Flight, point: &str, at_ms: i64| {
        json!({
            "state": "judged",
            "visits": [{"point_id": point, "lap": 1, "reached_at_ms": flight.at_ms(at_ms), "photos": []}],
            "missed_laps": [],
        })
    };
    assert_eq!(side(0, "a"), judged(&a, "A", 20_000));
    assert_eq!(
        side(0, "b"),
        json!({"state": "not_planned"}),
        "revision 2 dropped A"
    );
    assert_eq!(side(1, "a"), judged(&a, "B", 30_000));
    assert_eq!(
        side(1, "b"),
        judged(&b, "B", 20_000),
        "B pairs by its id across revisions"
    );
    assert_eq!(
        side(2, "a"),
        json!({"state": "not_planned"}),
        "revision 1 had no C"
    );
    assert_eq!(
        side(2, "b"),
        json!({"state": "judged", "visits": [], "missed_laps": [1]})
    );

    let (status, compared) = rig.compare(&a, &unjudged).await;
    assert_eq!(status, StatusCode::OK, "{compared}");
    assert_eq!(compared["b"]["verdict"]["state"], "events_missing");
    for point in &compared["points"].as_array().unwrap()[1..] {
        assert_eq!(
            point["b"],
            json!({"state": "unknown"}),
            "an unjudged run says nothing about its points: {compared}"
        );
    }

    let (status, body) = rig.compare(&a, &not_a_run).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "patrol_run_not_found");
    assert_eq!(
        body["params"],
        json!({"device_id": not_a_run.device, "sortie_id": not_a_run.sortie}),
        "the key that is not a run"
    );

    let (status, body) = rig.compare(&a, &a).await;
    assert_eq!(status, StatusCode::OK, "a run compared with itself: {body}");
}

#[tokio::test]
async fn patrol_route_errors() {
    let rig = Rig::new().await;
    let r = route(Firmware::Ardupilot, &two_points(), Form::Unrolled(1));
    let upload = rig.patrol(&r);
    let flights: Vec<Flight> = (1..=3)
        .map(|n| Flight::new(&sid(3, n), T0 + i64::from(n) * HOUR))
        .collect();
    for flight in &flights {
        rig.fly(flight, &upload, &r).await;
    }
    let (newest, middle, oldest) = (&flights[2], &flights[1], &flights[0]);

    let upper = R.to_ascii_uppercase();
    let (status, body) = rig.get(&format!("/patrols/{upper}/runs")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "invalid_route_key");
    assert_eq!(body["params"], json!({"value": upper}));

    let (status, body) = rig
        .get(&format!(
            "/patrols/{R}/compare?a={}&b={}",
            encode("dx-1/../x"),
            encode(&oldest.key_text())
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "invalid_sortie_key");
    assert_eq!(body["params"], json!({"value": "dx-1/../x"}));

    let (status, body) = rig
        .get(&format!(
            "/patrols/{R}/compare?b={}",
            encode(&oldest.key_text())
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "invalid_query", "a is required");

    let page = rig.ok(&format!("/patrols/{R}/runs?limit=0")).await;
    assert_eq!(listed(&page), [newest.key_text()], "limit 0 clamps to 1");

    let (status, body) = rig.get(&format!("/patrols/{R}/runs?cursor=nonsense")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "invalid_query");

    let first = rig.ok(&format!("/patrols/{R}/runs?limit=1")).await;
    assert_eq!(listed(&first), [newest.key_text()]);
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    assert_eq!(
        cursor,
        format!("t{}.{}.{}", newest.armed_ms, newest.device, newest.sortie),
        "the sortie list's cursor"
    );
    let key = newest.key();
    rig.store
        .write(Durability::Normal, move |tx| {
            index::remove(tx, &key)?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let next = rig
        .ok(&format!(
            "/patrols/{R}/runs?limit=1&cursor={}",
            encode(&cursor)
        ))
        .await;
    assert_eq!(
        listed(&next),
        [middle.key_text()],
        "a cursor whose sortie is gone resumes after its place"
    );
}
