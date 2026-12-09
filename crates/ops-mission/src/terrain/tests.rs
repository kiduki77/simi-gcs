use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use simi_geo::LonLat;
use simi_geo::raster::Bounds;
use simi_http::BoxFuture;
use tiff::encoder::{TiffEncoder, colortype};
use tiff::tags::Tag;
use tokio::sync::Notify;

use super::*;

const PPD: u32 = 10;

/// A GLO-30-laid-out tile at `PPD` posts a degree: post `(row, col)` at
/// `(lon + col / PPD, lat + 1 - row / PPD)`.
pub(crate) fn tile_bytes(lat: i16, lon: i16, ppd: u32, height: impl Fn(LonLat) -> f32) -> Vec<u8> {
    let step = 1.0 / f64::from(ppd);
    let mut values = Vec::new();
    for row in 0..ppd {
        for col in 0..ppd {
            values.push(height(LonLat {
                lon: f64::from(lon) + f64::from(col) * step,
                lat: f64::from(lat) + 1.0 - f64::from(row) * step,
            }));
        }
    }
    let mut bytes = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
    let mut image = encoder
        .new_image::<colortype::Gray32Float>(ppd, ppd)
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

fn put_tile(dir: &Path, lat: i16, lon: i16, height: impl Fn(LonLat) -> f32) {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{}.tif", glo30_tile_name(lat, lon)));
    std::fs::write(path, tile_bytes(lat, lon, PPD, height)).unwrap();
}

/// 100 m plus 50 m a degree east and 20 m a degree north.
fn plane(p: LonLat) -> f32 {
    (100.0 + 50.0 * (p.lon - 127.0) + 20.0 * (p.lat - 37.0)) as f32
}

pub(crate) enum Behaviour {
    Fail,
    NotFound,
    /// Serves after `release` is notified.
    Held(Arc<Notify>, HashMap<String, Vec<u8>>),
    Garbage,
}

pub(crate) struct Fake {
    enabled: AtomicBool,
    calls: AtomicUsize,
    behaviour: Mutex<Behaviour>,
}

impl Fake {
    pub(crate) fn new(enabled: bool, behaviour: Behaviour) -> Arc<Fake> {
        Arc::new(Fake {
            enabled: AtomicBool::new(enabled),
            calls: AtomicUsize::new(0),
            behaviour: Mutex::new(behaviour),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Glo30Remote for Fake {
    fn enabled(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { self.enabled.load(Ordering::SeqCst) })
    }

    fn download<'a>(
        &'a self,
        name: &'a str,
        dest: &'a Path,
    ) -> BoxFuture<'a, Result<Download, String>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (wait, bytes) = match &*self.behaviour.lock().unwrap() {
                Behaviour::Fail => return Err("connection refused".to_owned()),
                Behaviour::NotFound => return Ok(Download::NotFound),
                Behaviour::Garbage => (None, Some(b"<html>captive portal</html>".to_vec())),
                Behaviour::Held(release, tiles) => {
                    (Some(Arc::clone(release)), tiles.get(name).cloned())
                }
            };
            if let Some(release) = wait {
                release.notified().await;
            }
            match bytes {
                Some(bytes) => {
                    tokio::fs::write(dest, bytes).await.unwrap();
                    Ok(Download::Saved)
                }
                None => Ok(Download::NotFound),
            }
        })
    }
}

fn service(dir: &Path, remote: Arc<Fake>) -> Terrain {
    Terrain::new(
        TerrainConfig {
            dir: dir.to_owned(),
            posts_per_degree: PPD,
            memory_budget_bytes: 1 << 20,
            online_wait: Duration::from_millis(300),
            retry_after: RETRY_AFTER,
        },
        remote,
    )
}

fn ll(lat: f64, lon: f64) -> LonLat {
    LonLat { lon, lat }
}

fn known(elevation: Elevation) -> f64 {
    match elevation {
        Elevation::Known { amsl_m, source } => {
            assert_eq!(source, TerrainSource::CopernicusGlo30);
            amsl_m
        }
        Elevation::Unknown { reason } => panic!("unknown: {reason:?}"),
    }
}

fn unknown(reason: UnknownElevation) -> Elevation {
    Elevation::Unknown { reason }
}

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<serde_json::Value>,
}

/// The old backend's reading of the GLO-30-laid-out fixture tile (40 posts a degree) at every
/// post. Bilinear at a post is that post, so the two must agree.
#[tokio::test]
async fn elevation_matches_python() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../parity/fixtures/terrain");
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures.join("glo30_N37E127.tif"),
        dir.path().join(format!("{}.tif", glo30_tile_name(37, 127))),
    )
    .unwrap();
    let text = std::fs::read_to_string(fixtures.join("elevations.json")).unwrap();
    let fixture: Fixture = serde_json::from_str(&text).unwrap();
    let cases: Vec<&serde_json::Value> = fixture
        .cases
        .iter()
        .filter(|case| case["kind"] == "post" && case["tile"] == "glo30_N37E127.tif")
        .collect();
    assert_eq!(cases.len(), 1600);
    let terrain = Terrain::new(
        TerrainConfig {
            posts_per_degree: 40,
            ..TerrainConfig::glo30(dir.path().to_owned())
        },
        Fake::new(false, Behaviour::Fail),
    );
    let points: Vec<LonLat> = cases
        .iter()
        .map(|case| ll(case["lat"].as_f64().unwrap(), case["lon"].as_f64().unwrap()))
        .collect();
    for (chunk, cases) in points.chunks(MAX_POINTS).zip(cases.chunks(MAX_POINTS)) {
        let got = terrain.elevations(chunk).await.unwrap();
        for (elevation, case) in got.into_iter().zip(cases) {
            let want = case["elevation_m"].as_f64().unwrap();
            assert!((known(elevation) - want).abs() <= 0.01, "{case}");
        }
    }
}

#[tokio::test]
async fn bilinear_matches_known_values_inside_and_across_tiles() {
    let dir = tempfile::tempdir().unwrap();
    for (lat, lon) in [(37, 127), (37, 128), (36, 127), (36, 128)] {
        put_tile(dir.path(), lat, lon, plane);
    }
    let terrain = service(dir.path(), Fake::new(false, Behaviour::Fail));
    // A plane is reproduced exactly, inside a tile, past its last column, past its last row,
    // and at the corner of four tiles.
    let points = [
        ll(37.53, 127.44),
        ll(37.512_345, 127.987_654),
        ll(37.03, 127.31),
        ll(37.0, 128.0),
        ll(37.04, 127.96),
        ll(38.0, 127.0),
    ];
    let got = terrain.elevations(&points).await.unwrap();
    for (p, elevation) in points.iter().zip(got) {
        assert!(
            (known(elevation) - f64::from(plane(*p))).abs() < 1e-3,
            "{p:?}"
        );
    }
}

#[tokio::test]
async fn a_void_post_makes_unknown_only_where_it_carries_weight() {
    let dir = tempfile::tempdir().unwrap();
    // Post (row 2, col 3) at 37.8N 127.3E is void; the rest are 10 m except one 50 m post
    // at (row 2, col 5), 37.8N 127.5E.
    put_tile(dir.path(), 37, 127, |p| {
        let at = |lat: f64, lon: f64| (p.lat - lat).abs() < 1e-9 && (p.lon - lon).abs() < 1e-9;
        if at(37.8, 127.3) {
            -32768.0
        } else if at(37.8, 127.5) {
            50.0
        } else {
            10.0
        }
    });
    let terrain = service(dir.path(), Fake::new(false, Behaviour::Fail));
    let got = terrain
        .elevations(&[
            ll(37.83, 127.32),
            ll(37.8, 127.3),
            ll(37.8, 127.4),
            ll(37.8, 127.35),
            ll(37.75, 127.5),
            ll(37.85, 127.55),
        ])
        .await
        .unwrap();
    assert_eq!(got[0], unknown(UnknownElevation::Void));
    assert_eq!(got[1], unknown(UnknownElevation::Void));
    // On the neighbouring post, and halfway along an edge, the void post has no weight or half.
    assert!((known(got[2]) - 10.0).abs() < 1e-9);
    assert_eq!(got[3], unknown(UnknownElevation::Void));
    // Halfway down the edge below the 50 m post; a quarter cell into the cell beside it.
    assert!((known(got[4]) - 30.0).abs() < 1e-6);
    assert!((known(got[5]) - (10.0 + 40.0 * 0.5 * 0.5)).abs() < 1e-6);
}

#[tokio::test]
async fn offline_fallback_reports_code() {
    let dir = tempfile::tempdir().unwrap();
    put_tile(dir.path(), 37, 127, plane);
    let remote = Fake::new(true, Behaviour::Fail);
    let terrain = service(dir.path(), Arc::clone(&remote));
    let cached = ll(37.5, 127.5);
    let outside = ll(35.5, 127.5);

    let started = Instant::now();
    let got = terrain.elevations(&[cached, outside]).await.unwrap();
    assert!((known(got[0]) - f64::from(plane(cached))).abs() < 1e-3);
    assert_eq!(got[1], unknown(UnknownElevation::Offline));
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "a refused fetch answers at once"
    );
    assert_eq!(remote.calls(), 1);

    // The failure is remembered: no second fetch inside RETRY_AFTER.
    let got = terrain.elevations(&[outside]).await.unwrap();
    assert_eq!(got[0], unknown(UnknownElevation::Offline));
    assert_eq!(remote.calls(), 1);

    // With the fallback off nothing is fetched, and the cached tile still answers.
    let remote = Fake::new(false, Behaviour::Fail);
    let terrain = super::Terrain::new(
        TerrainConfig {
            posts_per_degree: PPD,
            ..TerrainConfig::glo30(dir.path().to_owned())
        },
        Arc::clone(&remote) as Arc<dyn Glo30Remote>,
    );
    let got = terrain.elevations(&[cached, outside]).await.unwrap();
    assert!(matches!(got[0], Elevation::Known { .. }));
    assert_eq!(got[1], unknown(UnknownElevation::FallbackOff));
    assert_eq!(remote.calls(), 0);
}

#[tokio::test]
async fn a_slow_fetch_answers_offline_then_fills_the_cache_once() {
    let dir = tempfile::tempdir().unwrap();
    let release = Arc::new(Notify::new());
    let tiles = HashMap::from([(glo30_tile_name(37, 127), tile_bytes(37, 127, PPD, plane))]);
    let remote = Fake::new(true, Behaviour::Held(Arc::clone(&release), tiles));
    let terrain = service(dir.path(), Arc::clone(&remote));
    let p = ll(37.5, 127.5);

    let started = Instant::now();
    let one = [p];
    let (a, b) = tokio::join!(terrain.elevations(&one), terrain.elevations(&one));
    let waited = started.elapsed();
    assert_eq!(a.unwrap()[0], unknown(UnknownElevation::Offline));
    assert_eq!(b.unwrap()[0], unknown(UnknownElevation::Offline));
    assert!(waited >= Duration::from_millis(300) && waited < Duration::from_secs(2));
    assert_eq!(remote.calls(), 1, "two requests share one fetch");

    release.notify_one();
    let got = loop {
        let got = terrain.elevations(&[p]).await.unwrap();
        if got[0] != unknown(UnknownElevation::Offline) {
            break got;
        }
        assert!(started.elapsed() < Duration::from_secs(10));
    };
    assert!((known(got[0]) - f64::from(plane(p))).abs() < 1e-3);
    assert_eq!(remote.calls(), 1);
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, [format!("{}.tif", glo30_tile_name(37, 127))]);
}

#[tokio::test]
async fn sea_tiles_and_bad_downloads_are_never_heights() {
    let dir = tempfile::tempdir().unwrap();
    let remote = Fake::new(true, Behaviour::NotFound);
    let terrain = service(dir.path(), Arc::clone(&remote));
    let sea = ll(34.5, 124.5);
    assert_eq!(
        terrain.elevations(&[sea]).await.unwrap()[0],
        unknown(UnknownElevation::NoCoverage)
    );
    assert_eq!(
        terrain.elevations(&[sea]).await.unwrap()[0],
        unknown(UnknownElevation::NoCoverage)
    );
    assert_eq!(remote.calls(), 1);
    assert_eq!(
        terrain.elevations(&[ll(55.5, 10.5)]).await.unwrap()[0],
        unknown(UnknownElevation::NoCoverage),
        "GLO-30 tiles narrow north of 50N and are not read"
    );

    let dir = tempfile::tempdir().unwrap();
    let remote = Fake::new(true, Behaviour::Garbage);
    let terrain = service(dir.path(), Arc::clone(&remote));
    assert_eq!(
        terrain.elevations(&[ll(37.5, 127.5)]).await.unwrap()[0],
        unknown(UnknownElevation::Offline)
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

    // A tile of the wrong layout on disk is unreadable, not a height.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(format!("{}.tif", glo30_tile_name(37, 127))),
        tile_bytes(37, 127, PPD + 1, plane),
    )
    .unwrap();
    let terrain = service(dir.path(), Fake::new(false, Behaviour::Fail));
    assert_eq!(
        terrain.elevations(&[ll(37.5, 127.5)]).await.unwrap()[0],
        unknown(UnknownElevation::Unreadable)
    );
}

#[tokio::test]
async fn a_path_is_sampled_within_its_spacing_and_its_ceiling_catches_the_ridge() {
    let dir = tempfile::tempdir().unwrap();
    // Flat 10 m with one 300 m post at 37.5N 127.5E.
    put_tile(dir.path(), 37, 127, |p| {
        if (p.lat - 37.5).abs() < 1e-9 && (p.lon - 127.5).abs() < 1e-9 {
            300.0
        } else {
            10.0
        }
    });
    let terrain = service(dir.path(), Fake::new(false, Behaviour::Fail));
    // West to east, 0.08 degrees north of the spike: through the cells above it.
    let points = [ll(37.58, 127.2), ll(37.58, 127.8), ll(37.6, 127.8)];
    let spacing = 5_000.0;
    let profile = terrain.path(&points, spacing).await.unwrap();
    assert_eq!(profile.legs.len(), 2);
    let first = profile.samples.first().unwrap();
    let last = profile.samples.last().unwrap();
    assert_eq!((first.at.lat_deg, first.at.lon_deg), (37.58, 127.2));
    assert_eq!((last.at.lat_deg, last.at.lon_deg), (37.6, 127.8));
    for pair in profile.samples.windows(2) {
        let gap = pair[1].distance_m - pair[0].distance_m;
        assert!(gap > 0.0 && gap <= spacing + 1e-6, "{gap}");
    }
    let total: f64 = profile.legs.iter().map(|leg| leg.length_m).sum();
    assert!((last.distance_m - total).abs() < 1e-6);
    // 0.6 degrees east at 37.58N is about 52.9 km: 11 steps of 5 km.
    assert!(
        (profile.legs[0].length_m - 52_870.0).abs() < 100.0,
        "{}",
        profile.legs[0].length_m
    );
    assert_eq!(profile.samples.iter().filter(|s| s.leg == 0).count(), 12);
    // The samples step over the spike; the first leg's ceiling does not, the second's is clear.
    let highest = profile
        .samples
        .iter()
        .map(|s| known(s.elevation))
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(highest < 300.0 * 0.5, "{highest}");
    assert_eq!(known(profile.legs[0].ceiling), 300.0);
    assert_eq!(known(profile.legs[1].ceiling), 10.0);

    // A dense profile sees the surface north of the spike, a fifth of the way up its cell.
    let dense = terrain.path(&points[..2], 100.0).await.unwrap();
    let peak = dense
        .samples
        .iter()
        .map(|s| known(s.elevation))
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(peak > 65.0 && peak <= 10.0 + 290.0 * 0.2 + 1e-9, "{peak}");
}

#[tokio::test]
async fn a_leg_along_a_post_line_and_a_diagonal_through_corners_see_their_cells() {
    let dir = tempfile::tempdir().unwrap();
    // One 99 m post at 37.3N 127.3E, the rest 1 m.
    put_tile(dir.path(), 37, 127, |p| {
        if (p.lat - 37.3).abs() < 1e-9 && (p.lon - 127.3).abs() < 1e-9 {
            99.0
        } else {
            1.0
        }
    });
    let terrain = service(dir.path(), Fake::new(false, Behaviour::Fail));
    let cases = [
        // Along the 37.3N post row through the spike, both directions.
        ([ll(37.3, 127.1), ll(37.3, 127.6)], 99.0),
        ([ll(37.3, 127.6), ll(37.3, 127.1)], 99.0),
        // Diagonal exactly through post corners, passing the spike.
        ([ll(37.1, 127.1), ll(37.5, 127.5)], 99.0),
        // Ending on the spike's post line, coming from the west: the cell west of it.
        ([ll(37.25, 127.1), ll(37.25, 127.3)], 99.0),
        // Well clear of it.
        ([ll(37.65, 127.1), ll(37.65, 127.6)], 1.0),
    ];
    for (points, ceiling) in cases {
        let profile = terrain.path(&points, 1_000.0).await.unwrap();
        assert_eq!(known(profile.legs[0].ceiling), ceiling, "{points:?}");
    }
}

#[tokio::test]
async fn the_grid_is_south_first_and_memory_stays_under_the_budget() {
    let dir = tempfile::tempdir().unwrap();
    put_tile(dir.path(), 37, 127, plane);
    let budget = 3 * 3 * PPD as usize * 4;
    let terrain = Terrain::new(
        TerrainConfig {
            dir: dir.path().to_owned(),
            posts_per_degree: PPD,
            memory_budget_bytes: budget,
            online_wait: Duration::from_millis(300),
            retry_after: RETRY_AFTER,
        },
        Fake::new(false, Behaviour::Fail),
    );
    let bounds = Bounds {
        south: 37.3,
        west: 127.2,
        north: 37.5,
        east: 127.45,
    };
    let heights = terrain.grid(bounds, 192).await.unwrap();
    // No denser than the east-west post spacing, 8.8 km: 0.0794 degrees north, 0.1 east.
    assert_eq!((heights.grid.cols, heights.grid.rows), (3, 3));
    assert_eq!(heights.elevations.len(), 9);
    assert!((known(heights.elevations[0]) - f64::from(plane(ll(37.3, 127.2)))).abs() < 1e-3);
    assert!((known(heights.elevations[8]) - f64::from(plane(ll(37.5, 127.45)))).abs() < 1e-3);
    assert!(
        known(heights.elevations[3]) > known(heights.elevations[0]),
        "row 1 is north"
    );
    assert!(terrain.resident_bytes() <= budget);
}

#[tokio::test]
async fn a_request_over_too_many_tiles_is_refused_before_fetching() {
    let dir = tempfile::tempdir().unwrap();
    let remote = Fake::new(true, Behaviour::Fail);
    let terrain = service(dir.path(), Arc::clone(&remote));
    let points: Vec<LonLat> = (0..10).map(|i| ll(35.5, 120.5 + f64::from(i))).collect();
    assert_eq!(
        terrain.elevations(&points).await,
        Err(TerrainRefusal::TooManyTiles { needed: 10 })
    );
    let long = [ll(37.5, 127.0), ll(37.5, 127.9)];
    assert!(matches!(
        terrain.path(&long, 1.0).await,
        Err(TerrainRefusal::PathTooLong { .. })
    ));
    assert_eq!(remote.calls(), 0);
}

/// Positions come from requests. Any f64, however far off the map, is unknown ground and never a
/// panic or an overflow.
#[tokio::test]
async fn any_position_reads_as_no_coverage_without_overflow() {
    let dir = tempfile::tempdir().unwrap();
    put_tile(dir.path(), 37, 127, plane);
    let terrain = service(dir.path(), Fake::new(false, Behaviour::Fail));
    let wild = [
        ll(37.5, f64::MAX),
        ll(37.5, f64::MIN),
        ll(f64::MAX, 127.5),
        ll(f64::MIN, f64::MIN),
        ll(37.5, f64::INFINITY),
        ll(f64::NAN, 127.5),
        ll(37.5, f64::NAN),
        ll(37.5, 180.5),
        ll(90.5, 127.5),
    ];
    let got = terrain.elevations(&wild).await.unwrap();
    for (p, elevation) in wild.iter().zip(got) {
        assert_eq!(elevation, unknown(UnknownElevation::NoCoverage), "{p:?}");
    }
    for &p in &wild {
        let refused_or_unknown = match terrain.path(&[ll(37.5, 127.5), p], 30.0).await {
            Err(_) => true,
            Ok(profile) => matches!(profile.legs[0].ceiling, Elevation::Unknown { .. }),
        };
        assert!(refused_or_unknown, "{p:?}");
    }
    assert!(
        terrain
            .path(&[ll(37.5, 127.5), ll(37.6, 127.6)], 0.0)
            .await
            .is_err()
    );
}
