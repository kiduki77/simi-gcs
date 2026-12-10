use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use simi_geo::raster::{ChunkCache, GeoRaster};
use simi_geo::{LonLat, ValidPolygon};
use world_api::Sha256;

use super::super::WALK_BUDGET;
use super::super::pyramid::{BLOCK_POSTS, Pyramid};
use super::super::sample::{CellWalk, corners};
use super::*;

/// 10 cm north-south at 37.5N, in degrees.
const STEP_LAT: f64 = 0.1 / 111_320.0;

fn step_lon(step_lat: f64) -> f64 {
    step_lat / 37.5_f64.to_radians().cos()
}

/// The place of post position `(col, row)` in a raster whose north-west post is at 37.5N 127E.
fn at((col, row): (f64, f64), step_lat: f64) -> LonLat {
    LonLat {
        lon: 127.0 + col * step_lon(step_lat),
        lat: 37.5 - row * step_lat,
    }
}

/// Square tiles of `tile` posts, uncompressed. Tile `(tx, ty)` holds `kinds[kind_of(tx, ty)]`,
/// row by row, and each kind is written once however many tiles share it, so a raster of
/// hundreds of millions of posts stays a small file. Posts `step_lat` apart north-south and
/// square on the ground at 37.5N, the north-west one at 37.5N 127E. Void is -32768.
fn tiled_geotiff(
    tile: u32,
    tiles: (u32, u32),
    step_lat: f64,
    kinds: &[Vec<f32>],
    kind_of: impl Fn(u32, u32) -> usize,
) -> Vec<u8> {
    let count = (tiles.0 * tiles.1) as usize;
    let tile_bytes = (tile * tile * 4) as usize;
    let entry = |tag: u16, kind: u16, count: usize, data: Vec<u8>| (tag, kind, count, data);
    let shorts = |v: &[u16]| v.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    let longs = |v: &[u32]| v.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    let doubles = |v: &[f64]| v.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    let keys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 2, 2048, 0, 1, 4326];
    let mut entries = vec![
        entry(256, 4, 1, longs(&[tile * tiles.0])),
        entry(257, 4, 1, longs(&[tile * tiles.1])),
        entry(258, 3, 1, shorts(&[32])),
        entry(259, 3, 1, shorts(&[1])),
        entry(262, 3, 1, shorts(&[1])),
        entry(277, 3, 1, shorts(&[1])),
        entry(322, 4, 1, longs(&[tile])),
        entry(323, 4, 1, longs(&[tile])),
        entry(324, 4, count, vec![0; count * 4]),
        entry(325, 4, count, longs(&vec![tile_bytes as u32; count])),
        entry(339, 3, 1, shorts(&[3])),
        entry(33550, 12, 3, doubles(&[step_lon(step_lat), step_lat, 0.0])),
        entry(33922, 12, 6, doubles(&[0.0, 0.0, 0.0, 127.0, 37.5, 0.0])),
        entry(34735, 3, 16, shorts(&keys)),
        entry(42113, 2, 7, b"-32768\0".to_vec()),
    ];
    let ifd_end = 8 + 2 + 12 * entries.len() + 4;
    let extra: usize = entries
        .iter()
        .filter(|e| e.3.len() > 4)
        .map(|e| e.3.len().next_multiple_of(4))
        .sum();
    let payload = ifd_end + extra;
    let offsets: Vec<u32> = (0..tiles.1)
        .flat_map(|ty| (0..tiles.0).map(move |tx| (tx, ty)))
        .map(|(tx, ty)| (payload + kind_of(tx, ty) * tile_bytes) as u32)
        .collect();
    entries[8].3 = longs(&offsets);
    let mut out = b"II".to_vec();
    out.extend(42u16.to_le_bytes());
    out.extend(8u32.to_le_bytes());
    out.extend((entries.len() as u16).to_le_bytes());
    let mut data = Vec::new();
    for (tag, kind, count, bytes) in &entries {
        out.extend(tag.to_le_bytes());
        out.extend(kind.to_le_bytes());
        out.extend((*count as u32).to_le_bytes());
        if bytes.len() <= 4 {
            let mut inline = bytes.clone();
            inline.resize(4, 0);
            out.extend(inline);
        } else {
            out.extend(((ifd_end + data.len()) as u32).to_le_bytes());
            data.extend(bytes);
            data.resize(data.len().next_multiple_of(4), 0);
        }
    }
    out.extend(0u32.to_le_bytes());
    out.extend(data);
    for kind in kinds {
        assert_eq!(kind.len(), (tile * tile) as usize);
        out.extend(kind.iter().flat_map(|v| v.to_le_bytes()));
    }
    out
}

/// A rectangle `inset` posts inside a `width` by `height` raster, its edges zigzagging by 5 posts
/// so its `vertices` are never in line.
fn zigzag_extent(
    width: f64,
    height: f64,
    inset: f64,
    vertices: usize,
    step_lat: f64,
) -> ValidPolygon {
    let corners = [
        (inset, inset),
        (width - inset, inset),
        (width - inset, height - inset),
        (inset, height - inset),
    ];
    let inward = [(0.0, 1.0), (-1.0, 0.0), (0.0, -1.0), (1.0, 0.0)];
    let mut ring = Vec::with_capacity(vertices);
    for side in 0..4 {
        let along = vertices / 4 + usize::from(side < vertices % 4);
        let (from, to) = (corners[side], corners[(side + 1) % 4]);
        for i in 0..along {
            let t = i as f64 / along as f64;
            let zig = if i % 2 == 1 { 5.0 } else { 0.0 };
            let col = from.0 + (to.0 - from.0) * t + inward[side].0 * zig;
            let row = from.1 + (to.1 - from.1) * t + inward[side].1 * zig;
            ring.push(at((col, row), step_lat));
        }
    }
    assert_eq!(ring.len(), vertices);
    ValidPolygon::from_ring(ring).unwrap()
}

fn sha256_of(path: &Path) -> Sha256 {
    Sha256::of(&std::fs::read(path).unwrap())
}

fn layer(
    dir: &Path,
    name: &str,
    tiff: &[u8],
    surface: TerrainSurface,
    extent: ValidPolygon,
) -> PackageLayer {
    let path = dir.join(name);
    std::fs::write(&path, tiff).unwrap();
    let raster = GeoRaster::open(&path).unwrap();
    let pyramid = Pyramid::load_or_build(&path, &raster, &Sha256::of(tiff), &extent).unwrap();
    PackageLayer {
        package: name.to_owned(),
        surface,
        raster,
        extent,
        pyramid,
    }
}

const TILE: u32 = 256;
/// 56 tiles of 256 posts 10 cm apart: 1.43 km a side.
const TILES: u32 = 56;

/// A spike: its post `(col, row)` and height.
type Spike = ((u32, u32), f32);
/// On the diagonal from the north-west corner.
const ON_LEG: Spike = ((5220, 5220), 70.0);
/// 20 posts off the diagonal, within one block of it.
const NEAR_LEG: Spike = ((5496, 5476), 75.0);
/// 512 posts off the diagonal.
const FAR_FROM_LEG: Spike = ((5732, 5220), 90.0);

/// Flat tiles of 50, 53 and 51 m, and three tiles of 50 m holding one spike each.
fn kinds() -> Vec<Vec<f32>> {
    let flat = |h: f32| vec![h; (TILE * TILE) as usize];
    let mut kinds = vec![flat(50.0), flat(53.0), flat(51.0)];
    for ((col, row), height) in [ON_LEG, NEAR_LEG, FAR_FROM_LEG] {
        let mut kind = flat(50.0);
        kind[((row % TILE) * TILE + col % TILE) as usize] = height;
        kinds.push(kind);
    }
    kinds
}

fn kind_of(tx: u32, ty: u32) -> usize {
    let spike = |((col, row), _): Spike| (col / TILE, row / TILE) == (tx, ty);
    [ON_LEG, NEAR_LEG, FAR_FROM_LEG]
        .into_iter()
        .position(spike)
        .map_or(((tx * 7 + ty * 3) % 3) as usize, |i| 3 + i)
}

fn height_at(kinds: &[Vec<f32>], col: u32, row: u32) -> f32 {
    kinds[kind_of(col / TILE, row / TILE)][((row % TILE) * TILE + col % TILE) as usize]
}

struct Fine {
    _dir: tempfile::TempDir,
    layers: Layers,
    cache: ChunkCache,
    kinds: Vec<Vec<f32>>,
}

/// A 10 cm DSM of 205 million posts with a 999-vertex extent, built once for the tests here.
fn fine() -> &'static Fine {
    static FINE: OnceLock<Fine> = OnceLock::new();
    FINE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let kinds = kinds();
        let tiff = tiled_geotiff(TILE, (TILES, TILES), STEP_LAT, &kinds, kind_of);
        let side = f64::from(TILE * TILES);
        let extent = zigzag_extent(side, side, 20.0, 999, STEP_LAT);
        let started = Instant::now();
        let layer = layer(dir.path(), "dsm", &tiff, TerrainSurface::Dsm, extent);
        eprintln!(
            "pyramid over {} posts built in {:?}",
            (TILE * TILES).pow(2),
            started.elapsed()
        );
        Fine {
            _dir: dir,
            layers: Layers(vec![layer]),
            cache: ChunkCache::new(64 << 20),
            kinds,
        }
    })
}

fn ceiling_amsl_m(ceiling: PackageCeiling) -> f64 {
    match ceiling {
        PackageCeiling::Whole((amsl_m, TerrainSource::WorldPackageDsm)) => amsl_m,
        other => panic!("the DSM covers the leg: {other:?}"),
    }
}

#[test]
fn a_2km_diagonal_leg_over_a_10cm_dsm_has_a_ceiling_within_a_block_of_the_true_one() {
    let fine = fine();
    let (from, to) = ((60.5, 60.5), (14280.5, 14280.5));
    let (a, b) = (at(from, STEP_LAT), at(to, STEP_LAT));
    let length_m = super::super::leg_length_m(a, b);
    assert!(length_m > 2000.0, "{length_m}");

    let cells = CellWalk::new((from.0, -from.1), (to.0, -to.1)).cells();
    let posts: Vec<(u32, u32)> = cells
        .iter()
        .flat_map(|&(ix, iy)| corners(ix, iy))
        .map(|(ix, iy)| (ix as u32, (-iy) as u32))
        .collect();
    let true_max = posts
        .iter()
        .map(|&(col, row)| height_at(&fine.kinds, col, row))
        .fold(f32::NEG_INFINITY, f32::max);
    assert_eq!(true_max, ON_LEG.1);
    // What stands within one block (and the post more around it) of a post the leg reaches.
    let reach = BLOCK_POSTS + 2;
    let within_reach = |((col, row), _): Spike| {
        posts
            .iter()
            .any(|&(c, r)| c.abs_diff(col) <= reach && r.abs_diff(row) <= reach)
    };
    let bound = [ON_LEG, NEAR_LEG, FAR_FROM_LEG]
        .into_iter()
        .filter(|&spike| within_reach(spike))
        .map(|(_, height)| height)
        .fold(53.0, f32::max);
    assert_eq!(bound, NEAR_LEG.1);

    let ceiling = ceiling_amsl_m(fine.layers.ceilings(&fine.cache, &[(a, b)], WALK_BUDGET)[0]);
    assert!(ceiling >= f64::from(true_max), "{ceiling}");
    assert!(ceiling <= f64::from(bound), "{ceiling}");
}

#[test]
fn a_500_point_survey_over_a_10cm_dsm_is_bounded_in_time() {
    let fine = fine();
    let points: Vec<LonLat> = (0..500u32)
        .map(|k| {
            let row = 100.0 + f64::from(k / 2) * 56.0;
            let east = (k % 4 == 1) || (k % 4 == 2);
            at((if east { 14200.0 } else { 100.0 }, row), STEP_LAT)
        })
        .collect();
    let legs: Vec<(LonLat, LonLat)> = points.windows(2).map(|w| (w[0], w[1])).collect();
    let started = Instant::now();
    let ceilings = fine.layers.ceilings(&fine.cache, &legs, WALK_BUDGET);
    let elapsed = started.elapsed();
    eprintln!("{} legs in {elapsed:?}", legs.len());
    assert_eq!(ceilings.len(), 499);
    for ceiling in ceilings {
        assert!(ceiling_amsl_m(ceiling) >= 50.0);
    }
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
}

/// 128 by 128 posts 1 m apart: blocks 1 and 2 of each axis reach no post past the raster.
fn small(dir: &Path, name: &str, height: f32, void: Option<(u32, u32)>) -> PackageLayer {
    let step_lat = 1.0 / 111_320.0;
    let tile = 16;
    let mut kinds = vec![vec![height; 256]];
    let mut holed = kinds[0].clone();
    if let Some((col, row)) = void {
        holed[((row % tile) * tile + col % tile) as usize] = -32768.0;
    }
    kinds.push(holed);
    let tiff = tiled_geotiff(tile, (8, 8), step_lat, &kinds, |tx, ty| {
        usize::from(void.is_some_and(|(col, row)| (col / tile, row / tile) == (tx, ty)))
    });
    let corner = |col: f64, row: f64| at((col, row), step_lat);
    let extent = ValidPolygon::from_ring(vec![
        corner(-1.0, -1.0),
        corner(128.0, -1.0),
        corner(128.0, 128.0),
        corner(-1.0, 128.0),
    ])
    .unwrap();
    layer(dir, name, &tiff, TerrainSurface::Dsm, extent)
}

#[test]
fn a_void_in_a_block_leaves_the_leg_to_older_layers_and_glo30() {
    let dir = tempfile::tempdir().unwrap();
    let step_lat = 1.0 / 111_320.0;
    let leg = [(at((40.5, 40.5), step_lat), at((90.5, 40.5), step_lat))];
    // 51 cells between posts, two blocks.
    let blocks = WalkBudget { leg: 10, path: 10 };
    let posts = WalkBudget {
        leg: 100,
        path: 100,
    };
    let cache = ChunkCache::new(1 << 20);
    let dsm = PackageCeiling::Whole;
    let source = TerrainSource::WorldPackageDsm;

    let whole = Layers(vec![small(dir.path(), "whole", 50.0, None)]);
    assert_eq!(whole.ceilings(&cache, &leg, blocks), [dsm((50.0, source))]);

    // The void is in a block the leg crosses, but not at a cell it crosses.
    let void = (60, 44);
    let holed = Layers(vec![small(dir.path(), "holed", 50.0, Some(void))]);
    assert_eq!(holed.ceilings(&cache, &leg, posts), [dsm((50.0, source))]);
    assert_eq!(
        holed.ceilings(&cache, &leg, blocks),
        [PackageCeiling::WithGlo30(Some((50.0, source)))]
    );

    // Walking the posts inside the holed block finds the void off the leg, within 27 visits.
    let refined = WalkBudget { leg: 30, path: 30 };
    assert_eq!(holed.ceilings(&cache, &leg, refined), [dsm((50.0, source))]);
    let on_leg = Layers(vec![small(dir.path(), "on_leg", 50.0, Some((60, 41)))]);
    assert_eq!(
        on_leg.ceilings(&cache, &leg, refined),
        [PackageCeiling::WithGlo30(Some((50.0, source)))]
    );

    let older = Layers(vec![
        small(dir.path(), "newer", 50.0, Some(void)),
        small(dir.path(), "older", 60.0, None),
    ]);
    assert_eq!(older.ceilings(&cache, &leg, blocks), [dsm((60.0, source))]);
}

#[test]
fn a_kept_pyramid_is_read_back_and_one_built_from_other_inputs_is_built_again() {
    let dir = tempfile::tempdir().unwrap();
    let built = small(dir.path(), "dsm", 50.0, Some((60, 44)));
    let path = dir.path().join("dsm");
    let kept = dir.path().join("dsm.pyramid");
    let sha256 = sha256_of(&path);
    let read = |extent: &ValidPolygon| {
        Pyramid::load_or_build(&path, &built.raster, &sha256, extent).unwrap()
    };
    assert_eq!(read(&built.extent), built.pyramid);

    std::fs::write(&kept, b"SIMIPYR1 cut short").unwrap();
    assert_eq!(read(&built.extent), built.pyramid);
    assert!(std::fs::read(&kept).unwrap().len() > 100);

    let step_lat = 1.0 / 111_320.0;
    let corner = |col: f64, row: f64| at((col, row), step_lat);
    let half = ValidPolygon::from_ring(vec![
        corner(-1.0, -1.0),
        corner(64.0, -1.0),
        corner(64.0, 128.0),
        corner(-1.0, 128.0),
    ])
    .unwrap();
    let other = read(&half);
    assert_ne!(other, built.pyramid);
    assert_eq!(other, Pyramid::build(&built.raster, &half).unwrap());
}

/// Reads the pyramid kept next to `dir/name` back into a layer over the same raster.
fn reload(dir: &Path, name: &str, like: &PackageLayer) -> PackageLayer {
    let path = dir.join(name);
    let raster = GeoRaster::open(&path).unwrap();
    let pyramid = Pyramid::load_or_build(&path, &raster, &sha256_of(&path), &like.extent).unwrap();
    PackageLayer {
        package: name.to_owned(),
        surface: like.surface,
        raster,
        extent: like.extent.clone(),
        pyramid,
    }
}

#[test]
fn a_damaged_kept_pyramid_is_built_again_and_never_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let built = small(dir.path(), "dsm", 50.0, None);
    let kept = dir.path().join("dsm.pyramid");
    let honest = std::fs::read(&kept).unwrap();
    let step_lat = 1.0 / 111_320.0;
    let leg = [(at((40.5, 40.5), step_lat), at((90.5, 40.5), step_lat))];
    let blocks = WalkBudget { leg: 10, path: 10 };
    let cache = ChunkCache::new(1 << 20);

    // Magic, then the key's 64 hex digits, then 5 bytes a block, then the checksum.
    let mut lowered = honest.clone();
    let body = 8 + 64..honest.len() - 32;
    for block in lowered[body].as_chunks_mut::<5>().0 {
        block[..4].copy_from_slice(&1.0f32.to_le_bytes());
    }
    for damaged in [lowered, vec![0; honest.len()]] {
        std::fs::write(&kept, &damaged).unwrap();
        let read = reload(dir.path(), "dsm", &built);
        assert_eq!(read.pyramid, built.pyramid);
        assert_eq!(
            Layers(vec![read]).ceilings(&cache, &leg, blocks),
            [PackageCeiling::Whole((
                50.0,
                TerrainSource::WorldPackageDsm
            ))]
        );
        assert_eq!(std::fs::read(&kept).unwrap(), honest);
    }
}

#[test]
fn a_pyramid_kept_for_another_raster_of_the_same_shape_is_built_again() {
    let dir = tempfile::tempdir().unwrap();
    let _lower = small(dir.path(), "lower", 50.0, None);
    let higher = small(dir.path(), "higher", 60.0, None);
    std::fs::copy(
        dir.path().join("lower.pyramid"),
        dir.path().join("higher.pyramid"),
    )
    .unwrap();
    let read = reload(dir.path(), "higher", &higher);
    assert_eq!(read.pyramid, higher.pyramid);
    let step_lat = 1.0 / 111_320.0;
    let leg = [(at((40.5, 40.5), step_lat), at((90.5, 40.5), step_lat))];
    assert_eq!(
        Layers(vec![read]).ceilings(
            &ChunkCache::new(1 << 20),
            &leg,
            WalkBudget { leg: 10, path: 10 }
        ),
        [PackageCeiling::Whole((
            60.0,
            TerrainSource::WorldPackageDsm
        ))]
    );
}

#[test]
fn the_extent_index_agrees_with_the_polygon_test_at_every_post() {
    let dir = tempfile::tempdir().unwrap();
    let step_lat = 1.0 / 111_320.0;
    let raster = small(dir.path(), "dsm", 50.0, None).raster;
    let corner = |col: f64, row: f64| at((col, row), step_lat);
    let on_post_lines = ValidPolygon::from_ring(vec![
        corner(10.0, 7.0),
        corner(100.0, 7.0),
        corner(100.0, 64.0),
        corner(70.0, 90.0),
        corner(10.0, 90.0),
    ])
    .unwrap();
    for extent in [
        on_post_lines,
        zigzag_extent(128.0, 128.0, 9.5, 61, step_lat),
    ] {
        let pyramid = Pyramid::build(&raster, &extent).unwrap();
        let (mut inside, mut outside) = (0, 0);
        for row in 0..raster.height() {
            for col in 0..raster.width() {
                let expected = covers(extent.ring(), raster.georef().post(row, col));
                let got = pyramid.contains(raster.georef(), extent.ring(), row, col);
                assert_eq!(got, expected, "post ({row}, {col})");
                *if expected { &mut inside } else { &mut outside } += 1;
            }
        }
        assert!(inside > 1000 && outside > 1000, "{inside} {outside}");
    }
}

/// The fine DSM's raster again, read as `surface`.
fn reopen(fine: &Fine, surface: TerrainSurface) -> PackageLayer {
    let path = fine._dir.path().join("dsm");
    let raster = GeoRaster::open(&path).unwrap();
    let extent = fine.layers.0[0].extent.clone();
    let pyramid = Pyramid::load_or_build(&path, &raster, &sha256_of(&path), &extent).unwrap();
    PackageLayer {
        package: format!("{surface:?}"),
        surface,
        raster,
        extent,
        pyramid,
    }
}

/// A survey of 250 lines 5.6 m apart over the fine DSM, its lines ending `inside` posts inside
/// the extent's edge, which zigzags between 20 and 25 posts from the raster's.
fn survey_near_the_edge(inside: f64) -> Vec<(LonLat, LonLat)> {
    let side = f64::from(TILE * TILES);
    let (west, east) = (25.0 + inside, side - 25.0 - inside);
    let points: Vec<LonLat> = (0..250u32)
        .flat_map(|line| {
            let row = 100.0 + f64::from(line) * 56.0;
            let ends = if line % 2 == 0 {
                [west, east]
            } else {
                [east, west]
            };
            ends.map(|col| at((col, row), STEP_LAT))
        })
        .collect();
    points.windows(2).map(|w| (w[0], w[1])).collect()
}

fn fall_backs(ceilings: &[PackageCeiling]) -> usize {
    ceilings
        .iter()
        .filter(|c| matches!(c, PackageCeiling::WithGlo30(_)))
        .count()
}

#[test]
fn a_dense_survey_ending_a_metre_inside_the_extent_never_falls_back_to_glo30() {
    let fine = fine();
    let behind = Layers(vec![
        reopen(fine, TerrainSurface::Dsm),
        reopen(fine, TerrainSurface::Dtm),
    ]);
    let legs = survey_near_the_edge(10.0);
    assert_eq!(legs.len(), 499);
    for layers in [&fine.layers, &behind] {
        let ceilings = layers.ceilings(&fine.cache, &legs, WALK_BUDGET);
        assert_eq!(fall_backs(&ceilings), 0);
        for ceiling in ceilings {
            assert!(ceiling_amsl_m(ceiling) >= 50.0);
        }
    }
}

/// Prints how many legs of [`survey_near_the_edge`] fall back to GLO-30 and how long their
/// ceilings take, five runs each. Run in release with `--ignored --nocapture`.
#[test]
#[ignore = "measurement"]
fn survey_near_the_extent_edge_table() {
    let fine = fine();
    let behind = Layers(vec![
        reopen(fine, TerrainSurface::Dsm),
        reopen(fine, TerrainSurface::Dtm),
    ]);
    for inside in [10.0, 30.0, 60.0, 100.0] {
        let legs = survey_near_the_edge(inside);
        for (name, layers) in [("DSM", &fine.layers), ("DSM+DTM", &behind)] {
            let mut times = Vec::new();
            let mut falls = Vec::new();
            for _ in 0..5 {
                let started = Instant::now();
                let ceilings = layers.ceilings(&fine.cache, &legs, WALK_BUDGET);
                times.push(started.elapsed());
                falls.push(fall_backs(&ceilings));
            }
            times.sort();
            eprintln!(
                "| {:.1} m | {name} | {} | {:?} | {:?} | {:?}..{:?} |",
                inside / 10.0,
                legs.len(),
                falls,
                times[2],
                times[0],
                times[4]
            );
        }
    }
}

/// xorshift64, so a fuzz case that fails can be run again.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// 1 m north-south.
const FUZZ_STEP: f64 = 1.0 / 111_320.0;

/// `tiles` tiles of `tile` posts, each its own random heights, with a `voids` share of void,
/// NaN and implausible posts.
fn fuzz_raster(
    dir: &Path,
    name: &str,
    rng: &mut Rng,
    tile: u32,
    tiles: (u32, u32),
    voids: f64,
) -> std::path::PathBuf {
    let kinds: Vec<Vec<f32>> = (0..tiles.0 * tiles.1)
        .map(|_| {
            (0..tile * tile)
                .map(|_| match rng.unit() {
                    u if u < voids * 0.5 => -32768.0,
                    u if u < voids * 0.7 => f32::NAN,
                    u if u < voids * 0.85 => 9500.0,
                    u if u < voids => -600.0,
                    _ => (rng.unit() * 200.0) as f32,
                })
                .collect()
        })
        .collect();
    let tiff = tiled_geotiff(tile, tiles, FUZZ_STEP, &kinds, |tx, ty| {
        (ty * tiles.0 + tx) as usize
    });
    let path = dir.join(name);
    std::fs::write(&path, tiff).unwrap();
    path
}

/// Random extents in post units: concave stars, ones with vertices on and one post off block
/// lines, on whole posts, and with edges a hair off a parallel.
fn fuzz_extents(rng: &mut Rng, width: f64, height: f64) -> Vec<ValidPolygon> {
    let s = f64::from(BLOCK_POSTS);
    let mut out = Vec::new();
    for attempt in 0..400 {
        if out.len() == 12 {
            break;
        }
        let (cx, cy) = (
            width * (0.3 + 0.4 * rng.unit()),
            height * (0.3 + 0.4 * rng.unit()),
        );
        let n = 5 + rng.below(40) as usize;
        let mut ring: Vec<(f64, f64)> = Vec::new();
        for i in 0..n {
            let angle = std::f64::consts::TAU * (i as f64 + 0.3 * rng.unit()) / n as f64;
            let r = (0.2 + 0.8 * rng.unit()) * width.min(height) * 0.6;
            let (mut col, mut row) = (cx + r * angle.cos(), cy + r * angle.sin());
            match attempt % 4 {
                1 => {
                    let off = [-1.0, 0.0, 1.0];
                    col = (col / s).round() * s + off[rng.below(3) as usize];
                    row = (row / s).round() * s + off[rng.below(3) as usize];
                }
                2 => (col, row) = (col.round(), row.round()),
                3 if i % 2 == 1 => {
                    if let Some(&(_, previous)) = ring.last() {
                        row = previous + [1e-9, -1e-9, 1e-7, 0.0][rng.below(4) as usize];
                    }
                }
                _ => {}
            }
            ring.push((col, row));
        }
        let ring = ring.into_iter().map(|p| at(p, FUZZ_STEP)).collect();
        if let Ok(extent) = ValidPolygon::from_ring(ring) {
            out.push(extent);
        }
    }
    out
}

fn reached(cover: Cover) -> (Option<f64>, bool) {
    match cover {
        Cover::None => (None, false),
        Cover::Part(height) => (Some(height), false),
        Cover::Whole(height) => (Some(height), true),
    }
}

#[test]
fn block_walks_never_read_lower_or_cover_more_than_post_walks() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ChunkCache::new(64 << 20);
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let (mut legs, mut whole_by_posts, mut whole_plain, mut whole_refined) = (0, 0, 0, 0);
    let rasters = [
        (16, (13, 11), 0.0003),
        (16, (12, 12), 0.0),
        (48, (4, 3), 0.001),
    ];
    for (case, (tile, tiles, voids)) in rasters.into_iter().enumerate() {
        let name = format!("walk{case}");
        let path = fuzz_raster(dir.path(), &name, &mut rng, tile, tiles, voids);
        let (w, h) = (f64::from(tile * tiles.0), f64::from(tile * tiles.1));
        let mut extents = fuzz_extents(&mut rng, w, h);
        let around = [(-1.0, -1.0), (w, -1.0), (w, h), (-1.0, h)];
        extents.push(ValidPolygon::from_ring(around.map(|p| at(p, FUZZ_STEP)).to_vec()).unwrap());
        for extent in extents {
            let raster = GeoRaster::open(&path).unwrap();
            let layer = PackageLayer {
                package: name.clone(),
                surface: TerrainSurface::Dsm,
                pyramid: Pyramid::build(&raster, &extent).unwrap(),
                raster,
                extent,
            };
            let s = f64::from(BLOCK_POSTS);
            for k in 0..400 {
                let mut pick = || -> (f64, f64) {
                    match k % 5 {
                        0 => (
                            rng.unit() * (w + 20.0) - 10.0,
                            rng.unit() * (h + 20.0) - 10.0,
                        ),
                        1 => (rng.below(8) as f64 * s, rng.below(8) as f64 * s),
                        2 => (
                            rng.below(8) as f64 * s + [-1.0, 1.0, 0.5][rng.below(3) as usize],
                            rng.unit() * h,
                        ),
                        3 => (rng.below(w as u64) as f64, rng.below(h as u64) as f64),
                        _ => (rng.unit() * w, rng.unit() * h),
                    }
                };
                let a = pick();
                let mut b = pick();
                if k % 7 == 0 {
                    let d = (rng.below(6) as f64 + 1.0) * s;
                    b = (a.0 + d, a.1 + d);
                }
                if k % 11 == 0 {
                    b.1 = a.1;
                }
                let Some(posts) = layer.plan(at(a, FUZZ_STEP), at(b, FUZZ_STEP), usize::MAX) else {
                    continue;
                };
                assert_eq!(posts.choices[posts.chosen].scale, 0);
                let (highest, whole) = reached(layer.cover(&cache, &posts));
                legs += 1;
                whole_by_posts += usize::from(whole);
                for scale in 1..=layer.pyramid.levels() {
                    for refine in [false, true] {
                        let walk = Walk {
                            ends: posts.ends,
                            clipped: posts.clipped,
                            choices: vec![Choice {
                                scale,
                                refine,
                                visits: 0,
                            }],
                            chosen: 0,
                        };
                        let (by_blocks, whole_by_blocks) = reached(layer.cover(&cache, &walk));
                        let leg = format!("case {case} {a:?}->{b:?} scale {scale} {refine}");
                        if let Some(highest) = highest {
                            assert!(by_blocks.is_some_and(|b| b >= highest), "{leg}");
                        }
                        assert!(!whole_by_blocks || whole, "{leg}");
                        if scale == 1 {
                            *if refine {
                                &mut whole_refined
                            } else {
                                &mut whole_plain
                            } += usize::from(whole_by_blocks);
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "{legs} legs, whole by posts {whole_by_posts}, by blocks {whole_plain}, refined {whole_refined}"
    );
    assert!(legs > 10_000, "{legs}");
    assert!(
        whole_plain < whole_by_posts,
        "{whole_plain} {whole_by_posts}"
    );
    assert_eq!(whole_refined, whole_by_posts);
}
