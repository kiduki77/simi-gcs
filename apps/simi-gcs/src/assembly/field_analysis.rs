//! The field analyser (G6-20) as the GCS wires it. Its reshoot requests go to G4-34 intake as
//! `Arrival::Field`, which only takes them in. A sortie's capture comes from the upload record it
//! flew and the library revision that record names, its ground from G4-05 terrain over the EGM2008
//! geoid, and the machine from the OS and `nvidia-smi`. The predictor helper (G6-21) runs when
//! `<install>/tools/predictor/` holds it and its three models.
//!
//! The kept V-World layers, the reshoot handles and the analyser are built once, before the
//! routes: a deletion must release the analyser's readers, and the analyser files into the same
//! intake the operator routes decide from.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fleet_registry::Registry;
use ops_api::{Sysid, SystemClock};
use ops_mission::Library;
use ops_mission::library::MissionKey;
use ops_mission::plan::{MissionIntent, MissionItem, MissionPlan};
use ops_mission::reshoot::{Arrival, IntakeError, ReshootIntake, ReshootStatus};
use ops_mission::survey::capture_manifest::CaptureManifest;
use ops_mission::survey::profiles::ProfileTag;
use ops_mission::survey::world_capture::{CapturePath, CaptureProfile, WorldCaptureStep};
use ops_mission::terrain::{Elevation, Terrain};
use ops_mission::upload::{HeldUpload, MissionAtArm, mission_at_arm, upload_capture};
use ops_mission::vworld::Spatial;
use ops_mission::world_import::WorldPackages;
use ops_records::Retrievals;
use ops_records::archive_io::SortieArchives;
use ops_records::field_analysis::{
    CapturePlan, ChildSample, ColmapInstall, ColmapPin, ColmapRunner, FieldAnalyses,
    FieldAnalysisParts, FieldAnalysisSettings, FieldGround, FieldGroundAnswer, FieldPlan,
    FieldPlans, GpuInfo, GpuVendor, GroundModel, HelperPredictorRunner, LonLatBounds, Machine,
    MachineResources, PredictorRunner, ReshootBasis, ReshootCamera, ReshootExposure,
    ReshootRequest, ReshootSink, SinkAnswer, SortiePart,
};
use ops_records::in_flight::InFlightAnalyses;
use simi_geo::raster::{Bounds, Grid, bilinear};
use simi_geo::{LonLat, ValidPolygon};
use simi_http::BoxFuture;
use simi_identity::GcsIdentity;
use simi_store::{Store, StoreError};
use tokio::sync::watch;

use super::ops::Ops;
use super::platform::settings::{SectionSettings, Settings, SettingsSection};
use super::platform::vworld::Vworld;
use super::reshoot::{ReshootParts, Reshoots};

/// The COLMAP builds the installer ships (`<install>/tools/colmap/{cuda,cpu}/`).
pub const PIN: &str = include_str!("../../../../deploy/windows/colmap.version");
/// The ground under a site is read at most this many posts a side.
const GROUND_POSTS: u32 = 128;
/// A saved change to the field analysis settings applies within this time.
const SETTINGS_RECHECK: Duration = Duration::from_secs(10);
/// `nvidia-smi` answers in well under a second; a hung driver must not hold the start.
const GPU_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// What [`open`] builds on.
#[derive(Clone, Copy)]
pub struct FieldParts<'a> {
    pub store: &'a Store,
    /// The install root, which holds `tools/colmap/` and `tools/predictor/`.
    pub root: &'a Path,
    /// `var/`.
    pub var: &'a Path,
    pub registry: &'a Registry,
    pub ops: &'a Ops,
    pub retrievals: &'a Retrievals,
    /// The cameras the capture join reads.
    pub sortie_archives: &'a SortieArchives,
    pub terrain: &'a Terrain,
    pub world_packages: &'a WorldPackages,
    pub vworld: &'a Vworld,
    pub identity: &'a GcsIdentity,
}

/// One per process: the kept V-World layers, the reshoot intake and decisions, and the field
/// and in-flight analysers that file into that intake.
pub struct FieldDomain {
    pub spatial: Spatial,
    pub reshoots: Reshoots,
    pub analyses: FieldAnalyses,
    /// The in-flight analyser (G4-35), filing into the same intake.
    pub in_flight: InFlightAnalyses,
}

/// Opens the analyser: an unfinished row of the last run is moved on, every work directory is
/// cleared, and landings are watched from now on.
pub async fn open(parts: FieldParts<'_>) -> Result<FieldDomain, StoreError> {
    let settings = Settings::new(parts.store.clone());
    let spatial =
        super::spatial::spatial(parts.store.clone(), parts.vworld.clone(), settings.clone());
    let library = Library::new(parts.store.clone());
    let reshoots = super::reshoot::reshoots(ReshootParts {
        store: parts.store.clone(),
        library: library.clone(),
        terrain: parts.terrain.clone(),
        buildings: Arc::new(ops_mission::buildings::KeptBuildings {
            packages: parts.world_packages.clone(),
            spatial: spatial.clone(),
        }),
        spatial_host: super::spatial::host(parts.vworld.clone(), settings.clone()),
        fences: super::missions::fence_source(parts.ops.fences.clone()),
        limit: Arc::new(super::ops::SettingsAltitudeLimit::new(settings.clone())),
    });
    let pin = ColmapPin::parse(PIN).expect("the shipped COLMAP pin parses");
    let root = std::path::absolute(parts.root).unwrap_or_else(|_| parts.root.to_owned());
    let predictor = HelperPredictorRunner::new(root.join("tools/predictor/models"));
    let predictor = if predictor.installed() {
        Some(Arc::new(predictor) as Arc<dyn PredictorRunner>)
    } else {
        tracing::info!("no predictor helper installed; field analysis runs without it");
        None
    };
    let plans = Arc::new(UploadPlans {
        store: parts.store.clone(),
        library,
        intake: reshoots.intake.clone(),
    });
    let ground: Arc<dyn FieldGround> = Arc::new(TerrainGround(parts.terrain.clone()));
    let sink: Arc<dyn ReshootSink> = Arc::new(FieldReshootSink::new(reshoots.intake.clone()));
    let settings = settings_feed(settings).await;
    let analyses = FieldAnalyses::open(FieldAnalysisParts {
        store: parts.store.clone(),
        retrievals: parts.retrievals.clone(),
        guard: parts.ops.guard.clone(),
        registered: super::records::registered(parts.registry),
        context: parts.sortie_archives.context(),
        plans: Arc::clone(&plans) as Arc<dyn FieldPlans>,
        ground: Arc::clone(&ground),
        machine: Arc::new(HostMachine::detect().await),
        sink: Arc::clone(&sink),
        runner: Arc::new(ColmapRunner),
        predictor,
        colmap: ColmapInstall::under(&root, pin),
        work_root: parts.var.join("field-analysis"),
        gcs_id: parts.identity.gcs_id().to_owned(),
        settings: Arc::clone(&settings),
        clock: Arc::new(SystemClock),
        on_state: None,
    })
    .await?;
    let in_flight = super::in_flight::start(
        super::in_flight::InFlightWiring {
            store: parts.store.clone(),
            plans: Arc::clone(&plans),
            ground: Arc::clone(&ground),
            sink: Arc::clone(&sink),
            gcs_id: parts.identity.gcs_id().to_owned(),
            settings: Arc::clone(&settings),
        },
        &parts.ops.manager,
    );
    Ok(FieldDomain {
        spatial,
        reshoots,
        analyses,
        in_flight,
    })
}

/// The `map.field_analysis` settings as saved now, read again every [`SETTINGS_RECHECK`] while
/// the analyser holds the feed.
async fn settings_feed(settings: Settings) -> Arc<dyn Fn() -> FieldAnalysisSettings + Send + Sync> {
    async fn read(settings: &Settings) -> Option<FieldAnalysisSettings> {
        match settings.read(SettingsSection::Map).await {
            Ok(view) => match view.settings {
                SectionSettings::Map(map) => Some(map.field_analysis.analyser()),
                _ => unreachable!("the map section reads as map settings"),
            },
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "map settings unreadable; field analysis settings kept"
                );
                None
            }
        }
    }
    let (feed, latest) = watch::channel(read(&settings).await.unwrap_or_default());
    tokio::spawn(async move {
        while !feed.is_closed() {
            tokio::time::sleep(SETTINGS_RECHECK).await;
            if let Some(now) = read(&settings).await {
                feed.send_if_modified(|kept| {
                    let changed = *kept != now;
                    *kept = now;
                    changed
                });
            }
        }
    });
    Arc::new(move || latest.borrow().clone())
}

/// [`ReshootIntake`] behind the analyser's port. It holds no decision handle.
pub(crate) struct FieldReshootSink {
    intake: ReshootIntake,
}

impl FieldReshootSink {
    pub(crate) fn new(intake: ReshootIntake) -> Self {
        FieldReshootSink { intake }
    }
}

impl ReshootSink for FieldReshootSink {
    fn submit(&self, request: ReshootRequest) -> BoxFuture<'_, SinkAnswer> {
        Box::pin(async move {
            match self.intake.intake(request, Arrival::Field).await {
                Ok(intake) => match intake.status {
                    ReshootStatus::Received => SinkAnswer::Received,
                    ReshootStatus::Planned => SinkAnswer::Planned,
                    ReshootStatus::Approved => SinkAnswer::Approved,
                    ReshootStatus::Rejected => SinkAnswer::Rejected,
                },
                Err(IntakeError::Invalid(error)) => {
                    SinkAnswer::Refused(format!("{}: {}", error.field, error.reason))
                }
                Err(IntakeError::Conflict { .. }) => SinkAnswer::Refused("conflict".to_owned()),
                Err(IntakeError::Storage) => SinkAnswer::Unavailable,
            }
        })
    }
}

/// A sortie's capture as this GCS's upload records and mission library tell it.
pub(super) struct UploadPlans {
    store: Store,
    library: Library,
    intake: ReshootIntake,
}

/// The upload a vehicle held when it armed and the first world capture it flies.
pub(super) enum Flown {
    NoCapture,
    Capture(Box<FlownCapture>),
}

pub(super) struct FlownCapture {
    pub(super) held: HeldUpload,
    /// The step of the flown revision that planned the capture's sortie.
    pub(super) step: WorldCaptureStep,
    pub(super) plan: CapturePlan,
}

impl FieldPlans for UploadPlans {
    fn of_sortie(&self, sysid: Sysid, armed_at_ms: i64, _: i64) -> BoxFuture<'_, FieldPlan> {
        Box::pin(async move {
            match self.flown(sysid, armed_at_ms).await {
                Some(Flown::NoCapture) => FieldPlan::NoCapture,
                Some(Flown::Capture(flown)) => FieldPlan::Capture(Box::new(flown.plan)),
                None => FieldPlan::Unknown,
            }
        })
    }
}

impl UploadPlans {
    /// `None` when a record, the revision it names, or its site cannot be read.
    pub(super) async fn flown(&self, sysid: Sysid, armed_at_ms: i64) -> Option<Flown> {
        let unreadable = |error: &StoreError| tracing::warn!(%error, "upload records unreadable");
        let held = match mission_at_arm(&self.store, sysid, armed_at_ms)
            .await
            .inspect_err(unreadable)
            .ok()?
        {
            MissionAtArm::Uploaded(held) => held,
            MissionAtArm::NoUpload => return Some(Flown::NoCapture),
            MissionAtArm::Unknown => return None,
        };
        let capture = upload_capture(&self.store, held.id)
            .await
            .inspect_err(unreadable)
            .ok()??;
        // A lane that flies two world captures in one sortie is analysed as its first.
        let Some(manifest) = capture.into_iter().next() else {
            return Some(Flown::NoCapture);
        };
        let key = MissionKey::parse(&held.library_key)?;
        let revision = self
            .library
            .revision(key, held.revision)
            .await
            .inspect_err(|error| {
                tracing::warn!(?error, upload_id = held.id, "flown revision unreadable");
            })
            .ok()?;
        let step = capture_step(&revision.plan, &manifest)?.clone();
        let path = step.path.as_ref()?;
        let site = ValidPolygon::from_ring(
            path.planned_for
                .site
                .iter()
                .map(|point| LonLat {
                    lon: point.lon_deg,
                    lat: point.lat_deg,
                })
                .collect(),
        )
        .inspect_err(|error| {
            tracing::warn!(?error, upload_id = held.id, "flown site is no polygon");
        })
        .ok()?;
        let revisit = path
            .planned_for
            .profiles
            .iter()
            .find_map(|profile| match profile {
                CaptureProfile::QualityGuidedRevisit { request } => Some(*request),
                _ => None,
            });
        let reshoot_round = match revisit {
            Some(request) => self.intake.round_of(request).await.ok()?,
            None => None,
        };
        let plan = CapturePlan {
            upload_id: held.id,
            site,
            basis: basis(path, &manifest),
            sortie_of: manifest
                .sortie
                .filter(|of| of.count > 1)
                .map(|of| SortiePart {
                    index: of.index,
                    count: of.count,
                }),
            reshoot: manifest
                .profiles
                .contains(&ProfileTag::QualityGuidedRevisit),
            reshoot_round,
            intent_digest: manifest.intent_digest,
        };
        Some(Flown::Capture(Box::new(FlownCapture { held, step, plan })))
    }
}

/// The planned world capture step of `plan` the manifest was made for: the one flying its
/// sortie, or any step of its path when none says.
fn capture_step<'a>(
    plan: &'a MissionPlan,
    manifest: &CaptureManifest,
) -> Option<&'a WorldCaptureStep> {
    let mut steps = plan
        .head
        .iter()
        .chain(plan.lanes.iter().flat_map(|lane| lane.steps.iter()))
        .chain(plan.tail.iter())
        .filter_map(|step| match &step.item {
            MissionItem::Intent {
                intent: MissionIntent::WorldCapture(capture),
            } => Some(capture.as_ref()),
            _ => None,
        })
        .filter(|capture| {
            capture
                .path
                .as_ref()
                .is_some_and(|path| path.manifest.intent_digest == manifest.intent_digest)
        });
    let sortie = manifest.sortie.map_or(0, |of| of.index);
    let first = steps.next()?;
    if first.sortie == sortie {
        return Some(first);
    }
    Some(
        steps
            .find(|capture| capture.sortie == sortie)
            .unwrap_or(first),
    )
}

fn basis(path: &CapturePath, manifest: &CaptureManifest) -> ReshootBasis {
    let camera = &manifest.camera;
    ReshootBasis {
        camera: ReshootCamera {
            label: camera.label.clone(),
            sensor_width_mm: camera.sensor_width_mm,
            sensor_height_mm: camera.sensor_height_mm,
            focal_length_mm: camera.focal_length_mm,
            image_width_px: camera.image_width_px,
            image_height_px: camera.image_height_px,
        },
        exposure: ReshootExposure {
            shutter_max_s: manifest.exposure.shutter_max_s,
            iso_max: manifest.exposure.iso_max,
        },
        targets: path.planned_for.targets,
    }
}

/// G4-05 terrain over a site, as heights above the ellipsoid.
struct TerrainGround(Terrain);

impl FieldGround for TerrainGround {
    fn over(&self, bounds: LonLatBounds) -> BoxFuture<'_, FieldGroundAnswer> {
        Box::pin(async move {
            let bounds = Bounds {
                south: bounds.south_west.lat,
                west: bounds.south_west.lon,
                north: bounds.north_east.lat,
                east: bounds.north_east.lon,
            };
            match self.0.grid(bounds, GROUND_POSTS).await {
                Ok(heights) => ground_grid(heights.grid, &heights.elevations),
                Err(refusal) => {
                    tracing::warn!(?refusal, "terrain refused the site's ground");
                    FieldGroundAnswer {
                        ground: Arc::new(GroundPosts {
                            grid: Grid {
                                bounds,
                                cols: 2,
                                rows: 2,
                            },
                            heights: vec![None; 4],
                        }),
                        partial: true,
                    }
                }
            }
        })
    }
}

/// Terrain posts in AMSL as heights above the ellipsoid: each post plus the EGM2008 undulation
/// there. A post without a height or outside the geoid grid has none.
fn ground_grid(grid: Grid, elevations: &[Elevation]) -> FieldGroundAnswer {
    let heights: Vec<Option<f64>> = grid
        .points()
        .zip(elevations)
        .map(|(at, elevation)| match elevation {
            Elevation::Known { amsl_m, .. } => {
                ops_records::capture_join::geoid_undulation_m(at.lat, at.lon)
                    .map(|undulation| amsl_m + undulation)
            }
            Elevation::Unknown { .. } => None,
        })
        .collect();
    let posts = usize::try_from(grid.cols * grid.rows).unwrap_or(usize::MAX);
    let partial = heights.len() != posts || heights.iter().any(Option::is_none);
    FieldGroundAnswer {
        ground: Arc::new(GroundPosts { grid, heights }),
        partial,
    }
}

/// A row-major grid of posts, the first row the southern edge, read bilinearly. No height
/// outside the grid or where a corner post has none.
struct GroundPosts {
    grid: Grid,
    heights: Vec<Option<f64>>,
}

impl GroundModel for GroundPosts {
    fn height_ellipsoid_m(&self, at: LonLat) -> Option<f64> {
        let Grid { bounds, cols, rows } = self.grid;
        let east = (at.lon - bounds.west) / (bounds.east - bounds.west);
        let north = (at.lat - bounds.south) / (bounds.north - bounds.south);
        if !((0.0..=1.0).contains(&east) && (0.0..=1.0).contains(&north)) {
            return None;
        }
        let cell = |fraction: f64, posts: u32| {
            let at = fraction * f64::from(posts - 1);
            // In range by the check above; the last post belongs to the cell before it.
            let index = (at.floor() as u32).min(posts - 2);
            (index, at - f64::from(index))
        };
        let (col, east) = cell(east, cols);
        let (row, north) = cell(north, rows);
        let post = |row: u32, col: u32| {
            let index = usize::try_from(row * cols + col).ok()?;
            self.heights.get(index).copied().flatten()
        };
        Some(bilinear(
            [
                post(row, col)?,
                post(row, col + 1)?,
                post(row + 1, col)?,
                post(row + 1, col + 1)?,
            ],
            east,
            north,
        ))
    }
}

/// The PC: its cores and memory, the NVIDIA GPU `nvidia-smi` names at start, its free memory when
/// asked, and a child's memory from the OS. No per-process GPU memory is read, so a COLMAP step's
/// `peak_vram_bytes` stays `null`.
struct HostMachine {
    cores: u32,
    ram_bytes: u64,
    gpu: Option<GpuInfo>,
    system: Mutex<sysinfo::System>,
}

impl HostMachine {
    async fn detect() -> HostMachine {
        let mut system = sysinfo::System::new();
        system.refresh_memory();
        let cores = std::thread::available_parallelism()
            .map_or(1, |cores| u32::try_from(cores.get()).unwrap_or(u32::MAX));
        HostMachine {
            cores,
            ram_bytes: system.total_memory(),
            gpu: nvidia_gpu().await,
            system: Mutex::new(system),
        }
    }
}

impl Machine for HostMachine {
    fn resources(&self) -> MachineResources {
        MachineResources {
            cores: self.cores,
            ram_bytes: self.ram_bytes,
            gpu: self.gpu.clone(),
        }
    }

    fn sample(&self, pid: u32) -> ChildSample {
        let pid = sysinfo::Pid::from_u32(pid);
        let mut system = self.system.lock().unwrap_or_else(PoisonError::into_inner);
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[pid]),
            true,
            sysinfo::ProcessRefreshKind::nothing().with_memory(),
        );
        ChildSample {
            rss_bytes: system.process(pid).map_or(0, sysinfo::Process::memory),
            vram_used_bytes: None,
        }
    }

    fn free_vram(&self) -> Option<u64> {
        self.gpu.as_ref()?;
        let (sent, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let output = std::process::Command::new("nvidia-smi")
                .args([
                    "--query-gpu=memory.total,memory.free",
                    "--format=csv,noheader,nounits",
                ])
                .output();
            let _ = sent.send(output);
        });
        let output = answer.recv_timeout(GPU_QUERY_TIMEOUT).ok()?.ok()?;
        if !output.status.success() {
            return None;
        }
        nvidia_smi_free(&String::from_utf8_lossy(&output.stdout))
    }
}

/// The free memory of the GPU with the most memory, from `<total MiB>, <free MiB>` lines.
fn nvidia_smi_free(text: &str) -> Option<u64> {
    text.lines()
        .filter_map(|line| {
            let (total, free) = line.split_once(',')?;
            let total: u64 = total.trim().parse().ok()?;
            let free: u64 = free.trim().parse().ok()?;
            Some((total, free.checked_mul(1 << 20)?))
        })
        .max_by_key(|(total, _)| *total)
        .map(|(_, free)| free)
}

/// The NVIDIA GPU with the most memory, from `nvidia-smi`, or `None` without one.
async fn nvidia_gpu() -> Option<GpuInfo> {
    let output = tokio::time::timeout(
        GPU_QUERY_TIMEOUT,
        tokio::process::Command::new("nvidia-smi")
            .args([
                "--query-gpu=name,memory.total",
                "--format=csv,noheader,nounits",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .inspect_err(|error| tracing::info!(%error, "no nvidia-smi; field analysis uses the CPU"))
    .ok()?;
    if !output.status.success() {
        tracing::info!(status = %output.status, "nvidia-smi failed; field analysis uses the CPU");
        return None;
    }
    nvidia_smi_gpu(&String::from_utf8_lossy(&output.stdout))
}

/// `<name>, <MiB>` lines.
fn nvidia_smi_gpu(text: &str) -> Option<GpuInfo> {
    text.lines()
        .filter_map(|line| {
            let (name, mib) = line.rsplit_once(',')?;
            let mib: u64 = mib.trim().parse().ok()?;
            Some(GpuInfo {
                name: name.trim().to_owned(),
                vendor: GpuVendor::Nvidia,
                vram_bytes: mib.checked_mul(1 << 20)?,
            })
        })
        .max_by_key(|gpu| gpu.vram_bytes)
}

#[cfg(test)]
mod machine_tests {
    use ops_mission::terrain::{TerrainSource, UnknownElevation};
    use ops_records::field_analysis::COLMAP_VERSION;

    use super::*;

    #[test]
    fn the_shipped_pin_parses_and_names_the_written_release() {
        let pin = ColmapPin::parse(PIN).expect("deploy/windows/colmap.version parses");
        assert_eq!(pin.version, COLMAP_VERSION);
    }

    #[test]
    fn nvidia_smi_names_the_largest_gpu() {
        let gpu = nvidia_smi_gpu("NVIDIA T400, 2048\nNVIDIA GeForce RTX 3060, 12288\n").unwrap();
        assert_eq!(gpu.name, "NVIDIA GeForce RTX 3060");
        assert_eq!(gpu.vram_bytes, 12288 << 20);
        assert_eq!(gpu.vendor, GpuVendor::Nvidia);
        assert!(nvidia_smi_gpu("").is_none());
        assert!(nvidia_smi_gpu("No devices were found\n").is_none());
    }

    #[test]
    fn nvidia_smi_free_reads_the_largest_gpu() {
        assert_eq!(
            nvidia_smi_free("2048, 1900\n8192, 6100\n"),
            Some(6100 << 20)
        );
        assert_eq!(nvidia_smi_free(""), None);
        assert_eq!(nvidia_smi_free("[N/A], [N/A]\n"), None);
    }

    #[test]
    fn ground_grid_converts_amsl_to_ellipsoid() {
        let grid = Grid {
            bounds: Bounds {
                south: 37.5,
                west: 127.0,
                north: 37.502,
                east: 127.002,
            },
            cols: 2,
            rows: 2,
        };
        let known = |amsl_m| Elevation::Known {
            amsl_m,
            source: TerrainSource::CopernicusGlo30,
        };
        let answer = ground_grid(grid, &[known(10.0), known(20.0), known(30.0), known(40.0)]);
        assert!(!answer.partial);
        let at = LonLat {
            lon: 127.0,
            lat: 37.5,
        };
        let undulation = ops_records::capture_join::geoid_undulation_m(at.lat, at.lon).unwrap();
        let height = answer.ground.height_ellipsoid_m(at).unwrap();
        assert!((height - (10.0 + undulation)).abs() < 1e-9, "{height}");
        let middle = answer
            .ground
            .height_ellipsoid_m(LonLat {
                lon: 127.001,
                lat: 37.501,
            })
            .unwrap();
        assert!((middle - (25.0 + undulation)).abs() < 0.05, "{middle}");
        assert_eq!(
            answer.ground.height_ellipsoid_m(LonLat {
                lon: 126.9,
                lat: 37.5
            }),
            None,
            "outside the grid"
        );

        let holey = ground_grid(
            grid,
            &[
                known(10.0),
                Elevation::Unknown {
                    reason: UnknownElevation::Void,
                },
                known(30.0),
                known(40.0),
            ],
        );
        assert!(holey.partial);
        assert_eq!(holey.ground.height_ellipsoid_m(at), None);
    }
}

#[cfg(test)]
#[path = "field_analysis_tests.rs"]
mod tests;
