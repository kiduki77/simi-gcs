use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::plan::PlanPoint;
use crate::survey::fleet::{FleetRejectionCode, FleetVehicle};

/// No terrain anywhere; counts how often it was asked.
#[derive(Default)]
struct NoGround {
    asked: AtomicUsize,
}

impl SurveyGround for NoGround {
    fn window(
        &self,
        _bounds: Bounds,
    ) -> Pin<Box<dyn Future<Output = Result<SurveyTerrain, FleetTerrainGap>> + Send + '_>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(FleetTerrainGap::NoData) })
    }
}

fn point(lat_deg: f64, lon_deg: f64) -> PlanPoint {
    PlanPoint { lat_deg, lon_deg }
}

fn request(side_m: f64, vehicles: usize) -> FleetSurveyRequest {
    let mut request = crate::survey::fleet::tests::small_request();
    let (lat, lon) = (36.35, 127.38);
    let (dlat, dlon) = (side_m / 111_000.0, side_m / 89_600.0);
    request.area = vec![
        point(lat, lon),
        point(lat, lon + dlon),
        point(lat + dlat, lon + dlon),
        point(lat + dlat, lon),
    ];
    request.vehicles = (0..vehicles)
        .map(|i| FleetVehicle {
            name: format!("v{i}"),
            home: point(
                lat - 60.0 / 111_000.0,
                lon + (10.0 + 12.0 * i as f64) / 89_600.0,
            ),
        })
        .collect();
    request
}

async fn finished(runs: &SurveyRuns, id: &str, within: Duration) -> SurveyRun {
    let deadline = Instant::now() + within;
    loop {
        let run = runs.get(id).expect("kept");
        if run.status != SurveyRunStatus::Running {
            return run;
        }
        assert!(
            Instant::now() < deadline,
            "run still {:?} at {:?}",
            run.stage,
            run
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cancel_stops_workers() {
    let runs = SurveyRuns::new(Arc::new(NoGround::default()), Some(2));
    // Three vehicles over 1.2 km at 2 cm/px: hundreds of cuts per heading, far more work than
    // the test waits for.
    let run = runs.start(request(1_200.0, 3)).expect("started");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let now = runs.get(&run.id).expect("kept");
        if now.stage == SurveyRunStage::Search && now.done >= 1 {
            break;
        }
        assert_eq!(now.status, SurveyRunStatus::Running, "{now:?}");
        assert!(Instant::now() < deadline, "search never started: {now:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let asked = Instant::now();
    let cancelled = runs.cancel(&run.id).expect("known");
    assert!(cancelled.cancel_requested);
    let end = finished(&runs, &run.id, Duration::from_secs(30)).await;
    assert_eq!(end.status, SurveyRunStatus::Cancelled);
    assert!(end.plan.is_none() && end.rejection.is_none());
    // The run ends only after every worker returned, so its search stopped short of the headings.
    assert_eq!(end.stage, SurveyRunStage::Search);
    assert!(
        end.done < end.total,
        "{} of {} headings searched",
        end.done,
        end.total
    );
    assert!(asked.elapsed() < Duration::from_secs(30));
    // The pool is free again.
    let next = runs.start(request(250.0, 1)).expect("the pool is free");
    assert_eq!(
        finished(&runs, &next.id, Duration::from_secs(60))
            .await
            .status,
        SurveyRunStatus::Done
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_refusals_end_before_terrain_is_read() {
    let ground = Arc::new(NoGround::default());
    let runs = SurveyRuns::new(ground.clone(), Some(1));
    let mut close = request(250.0, 2);
    close.vehicles[1].home = close.vehicles[0].home;
    let run = runs.start(close).expect("started");
    let end = finished(&runs, &run.id, Duration::from_secs(10)).await;
    assert_eq!(end.status, SurveyRunStatus::Rejected);
    assert_eq!(
        end.rejection.expect("refused").code,
        FleetRejectionCode::SurveyHomesTooClose
    );
    assert_eq!(ground.asked.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_run_at_a_time_and_progress_on_the_stream() {
    let runs = SurveyRuns::new(Arc::new(NoGround::default()), Some(1));
    let mut newest = runs.subscribe();
    let run = runs.start(request(250.0, 1)).expect("started");
    assert_eq!(
        runs.start(request(250.0, 1)),
        Err(SurveyRunError::Busy { id: run.id.clone() })
    );
    let mut stages = Vec::new();
    loop {
        newest.changed().await.expect("runs live");
        let seen = newest.borrow_and_update().clone().expect("a run");
        if stages.last() != Some(&seen.stage) {
            stages.push(seen.stage);
        }
        if seen.status != SurveyRunStatus::Running {
            assert_eq!(seen.status, SurveyRunStatus::Done);
            let plan = seen.plan.expect("planned");
            assert_eq!(
                plan.terrain,
                crate::survey::fleet::FleetTerrainCheck::NotChecked {
                    reason: FleetTerrainGap::NoData
                }
            );
            break;
        }
    }
    assert!(
        stages.contains(&SurveyRunStage::Terrain) && stages.contains(&SurveyRunStage::Search),
        "{stages:?}"
    );
    assert_eq!(runs.cancel("nobody"), Err(SurveyRunError::UnknownRun));
}

#[test]
fn the_terrain_grid_becomes_a_window_of_cells() {
    let grid = simi_geo::raster::Grid {
        bounds: Bounds {
            south: 36.0,
            west: 127.0,
            north: 36.002,
            east: 127.003,
        },
        cols: 4,
        rows: 3,
    };
    let known = |amsl_m| Elevation::Known {
        amsl_m,
        source: crate::terrain::TerrainSource::CopernicusGlo30,
    };
    // Row-major from the south: the southern row is 10..13, the northern 30..33, one hole.
    let mut elevations: Vec<Elevation> = (0..12)
        .map(|i| known(f64::from(10 * (i / 4 + 1) + i % 4)))
        .collect();
    elevations[11] = Elevation::Unknown {
        reason: crate::terrain::UnknownElevation::Void,
    };
    let window = window_of(&grid, &elevations).expect("heights");
    assert_eq!((window.rows, window.cols), (3, 4));
    let post = |lon: f64, lat: f64| window.ground(LonLat { lon, lat });
    use simi_geo::LonLat;
    // Between posts the highest of the four around counts.
    assert_eq!(post(127.0004, 36.0004), Some(21.0));
    assert_eq!(post(127.0004, 36.0019), Some(31.0));
    assert_eq!(post(127.0029, 36.0019), None);
    assert_eq!(post(127.01, 36.0004), None);
    assert_eq!(window.source, "Copernicus DEM GLO-30");
    let none = vec![
        Elevation::Unknown {
            reason: crate::terrain::UnknownElevation::Offline
        };
        12
    ];
    assert_eq!(window_of(&grid, &none), Err(FleetTerrainGap::NoData));
}

#[test]
fn every_situation_is_a_row_of_the_table() {
    let table = include_str!("../../../../../parity/error_semantics/table.tsv");
    for situation in SurveyRunError::situations() {
        assert!(
            table
                .lines()
                .any(|line| line.split('\t').next() == Some(*situation)),
            "{situation} is not a row of table.tsv"
        );
    }
}
