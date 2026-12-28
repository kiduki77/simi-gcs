//! Automatic survey runs (spec MIS-12): `POST /missions/survey/runs` starts one, `GET
//! /missions/survey/runs/{id}` reads it, `DELETE /missions/survey/runs/{id}` cancels it.
//!
//! A run checks its input, then reads the terrain window, then searches, in that order, so a
//! refusal the input alone decides never waits for terrain. The search runs on one rayon pool
//! kept for survey runs, and one run at a time holds it: a second start is `survey_run_busy`.
//! Runs live in memory only, the newest [`KEEP_RUNS`]; a finished plan goes into a mission and the
//! library keeps that. Progress goes out on the app stream as `ops` `survey_run`.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use simi_geo::raster::Bounds;
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use tokio::sync::watch;
use utoipa::ToSchema;

use super::fleet::{
    CheckedRequest, Control, FleetRejection, FleetSurveyPlan, FleetSurveyRequest, FleetTerrainGap,
    SurveyRunStage, SurveyTerrain, check_input, plan,
};
use crate::terrain::{Elevation, Terrain, TerrainRefusal, TerrainSurface, sources_of};

/// Finished runs kept for reading.
pub const KEEP_RUNS: usize = 20;
/// Posts a side of the terrain window: about 30 m over an 8 km site.
const TERRAIN_GRID_CELLS: u32 = 256;
const M_PER_DEG_LAT: f64 = 111_320.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurveyRunStatus {
    Running,
    Done,
    Rejected,
    Cancelled,
    /// The planner stopped on a fault; the log has it.
    Failed,
}

/// One automatic survey run.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SurveyRun {
    pub id: String,
    pub status: SurveyRunStatus,
    pub stage: SurveyRunStage,
    /// Progress within the stage.
    pub done: usize,
    pub total: usize,
    /// Unix milliseconds.
    pub started_at: i64,
    pub finished_at: Option<i64>,
    /// Asked to stop; the workers stop at their next check.
    pub cancel_requested: bool,
    /// Set when `rejected`.
    pub rejection: Option<FleetRejection>,
    /// Set when `done`.
    pub plan: Option<Box<FleetSurveyPlan>>,
}

/// Where a run reads the ground.
pub trait SurveyGround: Send + Sync + 'static {
    /// The heights over `bounds`, or why there are none.
    fn window(
        &self,
        bounds: Bounds,
    ) -> Pin<Box<dyn Future<Output = Result<SurveyTerrain, FleetTerrainGap>> + Send + '_>>;
}

impl SurveyGround for Terrain {
    fn window(
        &self,
        bounds: Bounds,
    ) -> Pin<Box<dyn Future<Output = Result<SurveyTerrain, FleetTerrainGap>> + Send + '_>> {
        Box::pin(async move {
            let heights =
                self.grid(bounds, TERRAIN_GRID_CELLS)
                    .await
                    .map_err(|refusal| match refusal {
                        TerrainRefusal::TooManyTiles { .. }
                        | TerrainRefusal::PathTooLong { .. } => FleetTerrainGap::TooLarge,
                    })?;
            window_of(&heights.grid, &heights.elevations)
        })
    }
}

/// The surface grid as a window of cells with a post at each centre, the northern row first.
/// A post without a height stays a hole: a path over it is refused, never assumed flat.
fn window_of(
    grid: &simi_geo::raster::Grid,
    elevations: &[Elevation],
) -> Result<SurveyTerrain, FleetTerrainGap> {
    if !elevations
        .iter()
        .any(|e| matches!(e, Elevation::Known { .. }))
    {
        return Err(FleetTerrainGap::NoData);
    }
    let b = grid.bounds;
    let (rows, cols) = (grid.rows as usize, grid.cols as usize);
    let step_lat = (b.north - b.south) / f64::from(grid.rows - 1);
    let step_lon = (b.east - b.west) / f64::from(grid.cols - 1);
    let mut heights = Vec::with_capacity(rows * cols);
    for row in (0..rows).rev() {
        for col in 0..cols {
            heights.push(match elevations[row * cols + col] {
                Elevation::Known { amsl_m, .. } => amsl_m,
                Elevation::Unknown { .. } => f64::NAN,
            });
        }
    }
    let sources = sources_of(elevations);
    let source = sources
        .iter()
        .map(|s| s.name)
        .collect::<Vec<_>>()
        .join(" + ");
    let surface_kind = if sources.iter().all(|s| s.surface == TerrainSurface::Dtm) {
        "dtm"
    } else {
        "dsm"
    };
    Ok(SurveyTerrain {
        west: b.west - step_lon / 2.0,
        north: b.north + step_lat / 2.0,
        step_lon,
        step_lat,
        rows,
        cols,
        heights,
        source,
        surface_kind: surface_kind.to_owned(),
        resolution_m: step_lat * M_PER_DEG_LAT,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum SurveyRunError {
    /// Another run holds the survey pool.
    Busy {
        id: String,
    },
    UnknownRun,
}

impl DomainError for SurveyRunError {
    fn code(&self) -> &'static str {
        match self {
            SurveyRunError::Busy { .. } => "survey_run_busy",
            SurveyRunError::UnknownRun => "survey_run_not_found",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            SurveyRunError::Busy { .. } => StatusCode::CONFLICT,
            SurveyRunError::UnknownRun => StatusCode::NOT_FOUND,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let SurveyRunError::Busy { id } = self {
            params.insert("id".into(), id.clone().into());
        }
        params
    }

    /// The refusals of a run come with the run, so the old 422 rejections are covered by its
    /// `rejection`. `survey_datum_missing` cannot be sent: an expanding square carries its datum.
    fn situations() -> &'static [&'static str] {
        &[
            "fleet_survey_start_run_survey_run_busy",
            "fleet_survey_runs_start_survey_run_busy",
            "fleet_survey_get_run_survey_run_not_found",
            "fleet_survey_cancel_run_survey_run_not_found",
            "fleet_survey_fleet_survey_rejection_survey_altitude_out_of_range",
            "fleet_survey_fleet_survey_rejection_survey_area_all_excluded",
            "fleet_survey_fleet_survey_rejection_survey_area_invalid",
            "fleet_survey_fleet_survey_rejection_survey_battery_exceeded",
            "fleet_survey_fleet_survey_rejection_survey_boundary_time_gap_short",
            "fleet_survey_fleet_survey_rejection_survey_camera_invalid",
            "fleet_survey_fleet_survey_rejection_survey_cross_pass_conflict",
            "fleet_survey_fleet_survey_rejection_survey_cross_pass_items",
            "fleet_survey_fleet_survey_rejection_survey_datum_missing",
            "fleet_survey_fleet_survey_rejection_survey_home_too_far",
            "fleet_survey_fleet_survey_rejection_survey_homes_too_close",
            "fleet_survey_fleet_survey_rejection_survey_no_allocation",
            "fleet_survey_fleet_survey_rejection_survey_no_feasible_plan",
            "fleet_survey_fleet_survey_rejection_survey_terrain_ceiling",
            "fleet_survey_fleet_survey_rejection_survey_terrain_clearance",
            "fleet_survey_fleet_survey_rejection_survey_terrain_incomplete",
            "fleet_survey_fleet_survey_rejection_survey_transit_layers_short",
            "fleet_survey_fleet_survey_rejection_survey_vehicle_count",
            "fleet_survey_assistant_revise_survey_run_not_done",
            "fleet_survey_assistant_summary_survey_run_not_done",
            "fleet_survey_assistant_survey_run_not_done",
            "fleet_survey_finished_run_survey_run_not_done",
            "fleet_survey_finished_run_survey_run_not_found",
            // The planner's refusal rides in the run's `rejection`.
            "area_survey_planner_plan_area_survey_mission_too_large",
            "area_survey_planner_plan_area_survey_mission_too_large_2",
            "area_survey_planner_plan_area_survey_zero_coverage",
            "corridor_survey_planner_plan_corridor_survey_corridor_geometry_unsupported",
            "corridor_survey_planner_plan_corridor_survey_corridor_geometry_unsupported_2",
            "corridor_survey_planner_plan_corridor_survey_corridor_geometry_unsupported_3",
            "corridor_survey_planner_plan_corridor_survey_mission_too_large",
            "corridor_survey_planner_plan_corridor_survey_mission_too_large_2",
            "errors_mission_profile_altitude_out_of_range",
            "errors_mission_share_disjoint",
            "errors_mission_share_too_thin",
        ]
    }
}

impl IntoResponse for SurveyRunError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

struct Entry {
    run: SurveyRun,
    cancel: Arc<AtomicBool>,
}

struct Inner {
    runs: Mutex<VecDeque<Entry>>,
    newest: watch::Sender<Option<SurveyRun>>,
    ground: Arc<dyn SurveyGround>,
    pool: Arc<rayon::ThreadPool>,
}

/// The survey runs of this process.
#[derive(Clone)]
pub struct SurveyRuns {
    inner: Arc<Inner>,
}

fn now_ms() -> i64 {
    crate::vworld::now_ms().unwrap_or(0)
}

fn new_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source works");
    hex::encode(bytes)
}

impl SurveyRuns {
    /// `threads` workers for the search; the default leaves one core to the rest of the GCS.
    pub fn new(ground: Arc<dyn SurveyGround>, threads: Option<usize>) -> SurveyRuns {
        let threads = threads.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get().saturating_sub(1))
                .max(1)
        });
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("survey-run-{i}"))
            .build()
            .expect("the survey pool starts");
        SurveyRuns {
            inner: Arc::new(Inner {
                runs: Mutex::new(VecDeque::new()),
                newest: watch::channel(None).0,
                ground,
                pool: Arc::new(pool),
            }),
        }
    }

    /// The newest run, after each move.
    pub fn subscribe(&self) -> watch::Receiver<Option<SurveyRun>> {
        self.inner.newest.subscribe()
    }

    pub fn get(&self, id: &str) -> Option<SurveyRun> {
        let runs = self.inner.runs.lock().expect("runs lock");
        runs.iter().find(|e| e.run.id == id).map(|e| e.run.clone())
    }

    /// Asks a running run to stop. A finished run is left as it was.
    pub fn cancel(&self, id: &str) -> Result<SurveyRun, SurveyRunError> {
        let run = {
            let mut runs = self.inner.runs.lock().expect("runs lock");
            let entry = runs
                .iter_mut()
                .find(|e| e.run.id == id)
                .ok_or(SurveyRunError::UnknownRun)?;
            if entry.run.status == SurveyRunStatus::Running {
                entry
                    .cancel
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                entry.run.cancel_requested = true;
            }
            entry.run.clone()
        };
        self.publish(&run);
        Ok(run)
    }

    pub fn start(&self, request: FleetSurveyRequest) -> Result<SurveyRun, SurveyRunError> {
        let cancel = Arc::new(AtomicBool::new(false));
        let run = {
            let mut runs = self.inner.runs.lock().expect("runs lock");
            if let Some(busy) = runs
                .iter()
                .find(|e| e.run.status == SurveyRunStatus::Running)
            {
                return Err(SurveyRunError::Busy {
                    id: busy.run.id.clone(),
                });
            }
            let run = SurveyRun {
                id: new_id(),
                status: SurveyRunStatus::Running,
                stage: SurveyRunStage::Input,
                done: 0,
                total: 0,
                started_at: now_ms(),
                finished_at: None,
                cancel_requested: false,
                rejection: None,
                plan: None,
            };
            runs.push_back(Entry {
                run: run.clone(),
                cancel: Arc::clone(&cancel),
            });
            while runs.len() > KEEP_RUNS {
                runs.pop_front();
            }
            run
        };
        self.publish(&run);
        let runs = self.clone();
        let id = run.id.clone();
        tokio::spawn(async move { runs.drive(id, request, cancel).await });
        Ok(run)
    }

    fn publish(&self, run: &SurveyRun) {
        self.inner.newest.send_replace(Some(run.clone()));
    }

    fn update(&self, id: &str, change: impl FnOnce(&mut SurveyRun)) {
        let run = {
            let mut runs = self.inner.runs.lock().expect("runs lock");
            let Some(entry) = runs.iter_mut().find(|e| e.run.id == id) else {
                return;
            };
            change(&mut entry.run);
            entry.run.clone()
        };
        self.publish(&run);
    }

    fn end(&self, id: &str, status: SurveyRunStatus, outcome: impl FnOnce(&mut SurveyRun)) {
        self.update(id, |run| {
            run.status = status;
            run.finished_at = Some(now_ms());
            outcome(run);
        });
    }

    async fn drive(self, id: String, request: FleetSurveyRequest, cancel: Arc<AtomicBool>) {
        let checked: CheckedRequest = match check_input(request) {
            Ok(checked) => checked,
            Err(rejection) => {
                self.end(&id, SurveyRunStatus::Rejected, |run| {
                    run.rejection = Some(rejection);
                });
                return;
            }
        };
        self.update(&id, |run| run.stage = SurveyRunStage::Terrain);
        let terrain = self.inner.ground.window(checked.terrain_bounds()).await;
        if let Err(gap) = &terrain {
            tracing::info!(
                ?gap,
                "automatic survey without terrain: flat ground assumed"
            );
        }
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            self.end(&id, SurveyRunStatus::Cancelled, |_| {});
            return;
        }
        let progress = {
            let runs = self.clone();
            let id = id.clone();
            move |stage: SurveyRunStage, done: usize, total: usize| {
                runs.update(&id, |run| {
                    run.stage = stage;
                    run.done = done;
                    run.total = total;
                });
            }
        };
        let control = Control::new(Arc::clone(&cancel), progress);
        let pool = Arc::clone(&self.inner.pool);
        let result = tokio::task::spawn_blocking(move || {
            pool.install(|| plan(&checked, terrain.as_ref().map_err(|gap| *gap), &control))
        })
        .await;
        match result {
            Ok(None) => self.end(&id, SurveyRunStatus::Cancelled, |_| {}),
            Ok(Some(Ok(plan))) => self.end(&id, SurveyRunStatus::Done, |run| {
                run.plan = Some(Box::new(plan));
            }),
            Ok(Some(Err(rejection))) => self.end(&id, SurveyRunStatus::Rejected, |run| {
                run.rejection = Some(rejection);
            }),
            Err(error) => {
                tracing::error!(%error, "automatic survey planner failed");
                self.end(&id, SurveyRunStatus::Failed, |_| {});
            }
        }
    }
}

/// `POST /missions/survey/runs`, `GET` and `DELETE /missions/survey/runs/{id}`, for
/// `/api/ops/v1`. Planning stores nothing and sends nothing to a vehicle.
pub fn routes(runs: SurveyRuns) -> Routes {
    let operate = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("planning only: nothing is stored or sent to a vehicle"),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(start_survey_run), operate)
        .route(
            simi_http::handler!(get_survey_run),
            RouteSpec {
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
                ..operate
            },
        )
        .route(simi_http::handler!(cancel_survey_run), operate)
        .with_state(runs)
}

/// Starts an automatic survey run. Refusals, the plan and progress come with the run: read it
/// with `GET /missions/survey/runs/{id}` or follow the app stream's `ops` `survey_run`.
#[utoipa::path(post, path = "/missions/survey/runs", request_body = FleetSurveyRequest,
    responses(
        (status = 202, body = SurveyRun),
        (status = 409, description = "`survey_run_busy` with the running run's `id`"),
    ))]
async fn start_survey_run(
    State(runs): State<SurveyRuns>,
    Json(request): Json<FleetSurveyRequest>,
) -> Result<(StatusCode, Json<SurveyRun>), SurveyRunError> {
    let run = runs.start(request)?;
    Ok((StatusCode::ACCEPTED, Json(run)))
}

/// One run: its stage and progress, then its plan or refusal.
#[utoipa::path(get, path = "/missions/survey/runs/{id}", params(("id" = String, Path)),
    responses(
        (status = 200, body = SurveyRun),
        (status = 404, description = "`survey_run_not_found`"),
    ))]
async fn get_survey_run(
    State(runs): State<SurveyRuns>,
    Path(id): Path<String>,
) -> Result<Json<SurveyRun>, SurveyRunError> {
    runs.get(&id).map(Json).ok_or(SurveyRunError::UnknownRun)
}

/// Cancels a running run; its workers stop at their next check and it ends `cancelled`. A
/// finished run is left as it was.
#[utoipa::path(delete, path = "/missions/survey/runs/{id}", params(("id" = String, Path)),
    responses(
        (status = 200, body = SurveyRun),
        (status = 404, description = "`survey_run_not_found`"),
    ))]
async fn cancel_survey_run(
    State(runs): State<SurveyRuns>,
    Path(id): Path<String>,
) -> Result<Json<SurveyRun>, SurveyRunError> {
    runs.cancel(&id).map(Json)
}

#[cfg(test)]
mod tests;
