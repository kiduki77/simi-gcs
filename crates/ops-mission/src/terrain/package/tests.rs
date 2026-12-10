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
    let blocks = WalkBudget {
        leg: 10,
        path: 10,
        plan: usize::MAX,
    };
    let posts = WalkBudget {
        leg: 100,
        path: 100,
        plan: usize::MAX,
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
    let refined = WalkBudget {
        leg: 30,
        path: 30,
        plan: usize::MAX,
    };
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
    let blocks = WalkBudget {
        leg: 10,
        path: 10,
        plan: usize::MAX,
    };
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
            WalkBudget {
                leg: 10,
                path: 10,
                plan: usize::MAX
            }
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
                let Some(posts) =
                    layer.plan(at(a, FUZZ_STEP), at(b, FUZZ_STEP), usize::MAX, &mut {
                        usize::MAX
                    })
                else {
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

/// Posts with nonzero bilinear weight anywhere on the closed stretch [t0, t1] of a -> b, in
/// local units (x east, y north).
fn weighted_posts(
    a: (f64, f64),
    b: (f64, f64),
    t0: f64,
    t1: f64,
) -> std::collections::BTreeSet<(i64, i64)> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let p = |t: f64| (a.0 + t * dx, a.1 + t * dy);
    let mut events: Vec<(f64, Option<(f64, f64)>)> = vec![(t0, None), (t1, None)];
    for (start, d, axis) in [(a.0, dx, 0), (a.1, dy, 1)] {
        if d == 0.0 {
            continue;
        }
        let (lo, hi) = {
            let (u, v) = (start + t0 * d, start + t1 * d);
            (u.min(v), u.max(v))
        };
        let mut k = lo.ceil();
        while k <= hi {
            let t = (k - start) / d;
            let mut q = p(t);
            if axis == 0 {
                q.0 = k;
            } else {
                q.1 = k;
            }
            events.push((t, Some(q)));
            k += 1.0;
        }
    }
    events.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut out = std::collections::BTreeSet::new();
    let mut add = |q: (f64, f64)| {
        for post in super::super::sample::weighted_at(q).0.into_iter().flatten() {
            out.insert(post);
        }
    };
    for w in events.windows(2) {
        let mid = (w[0].0 + w[1].0) / 2.0;
        if mid >= t0 && mid <= t1 {
            add(p(mid));
        }
    }
    for (t, q) in events {
        if t >= t0 && t <= t1 {
            add(q.unwrap_or_else(|| p(t)));
        }
    }
    out
}

fn walk_posts(w: &CellWalk) -> std::collections::BTreeSet<(i64, i64)> {
    w.cells()
        .into_iter()
        .flat_map(|(x, y)| corners(x, y))
        .collect()
}

#[test]
fn a_cell_walk_reaches_every_post_that_carries_weight() {
    let mut rng = Rng(0xdead_beef_1234_5678);
    let mut legs: Vec<((f64, f64), (f64, f64))> = Vec::new();
    // exact diagonals, anti-diagonals, slopes through corners, along lines, short, long
    for k in 0..6 {
        let s = 32.0 * f64::from(k);
        legs.push(((s, -s), (s + 96.0, -s - 96.0)));
        legs.push(((s + 96.0, -s), (s, -s - 96.0)));
        legs.push(((s, -s), (s + 64.0, -s - 32.0)));
        legs.push(((s, -s), (s + 64.0, -s)));
        legs.push(((s, -s - 0.5), (s + 64.0, -s - 0.5)));
        legs.push(((s, -s), (s, -s - 64.0)));
        legs.push(((s + 0.25, -s - 0.25), (s + 0.26, -s - 0.27)));
        legs.push(((s + 0.9999999, -s), (s + 1.0000001, -s - 1e-7)));
        legs.push(((s, -s), (s + 1e-9, -s - 1e-9)));
        legs.push((
            (s + 3.0, -s - 7.0),
            (s + 3.0 + 1e-12, -s - 7.0 + 30000.0 * 1e-12),
        ));
        legs.push(((s, -s), (s + 30000.0, -s - 29999.0)));
        legs.push(((s + 0.5, -s - 0.5), (s + 30000.5, -s - 0.5 - 1e-6)));
    }
    for _ in 0..4000 {
        let r = |rng: &mut Rng| match rng.below(4) {
            0 => rng.below(200) as f64,
            1 => rng.below(200) as f64 + 0.5,
            2 => rng.unit() * 200.0,
            _ => (rng.below(7) * 32) as f64,
        };
        let a = (r(&mut rng), -r(&mut rng));
        let b = match rng.below(3) {
            0 => (r(&mut rng), -r(&mut rng)),
            1 => {
                let d = r(&mut rng);
                (a.0 + d, a.1 - d)
            }
            _ => {
                let d = r(&mut rng);
                (a.0 - d, a.1 - d * 0.5)
            }
        };
        if a != b {
            legs.push((a, b));
        }
    }
    let (mut whole_fail, mut part_fail, mut checked) = (0, 0, 0);
    for &(a, b) in &legs {
        if a == b {
            continue;
        }
        let exact = weighted_posts(a, b, 0.0, 1.0);
        let walked = walk_posts(&CellWalk::new(a, b));
        let missing: Vec<_> = exact.difference(&walked).collect();
        if !missing.is_empty() {
            whole_fail += 1;
            eprintln!(
                "WHOLE miss {a:?}->{b:?}: {:?}",
                &missing[..missing.len().min(4)]
            );
        }
        for _ in 0..8 {
            let (u, v) = (rng.unit(), rng.unit());
            let (t0, t1) = (u.min(v), u.max(v));
            let ex = weighted_posts(a, b, t0, t1);
            let wk = walk_posts(&CellWalk::new(a, b).part((t0, t1)));
            let miss: Vec<_> = ex.difference(&wk).collect();
            checked += 1;
            if !miss.is_empty() {
                part_fail += 1;
                if part_fail < 10 {
                    eprintln!(
                        "PART miss {a:?}->{b:?} [{t0},{t1}]: {:?}",
                        &miss[..miss.len().min(4)]
                    );
                }
            }
        }
    }
    eprintln!(
        "legs {} whole_fail {whole_fail} parts {checked} part_fail {part_fail}",
        legs.len()
    );
    assert_eq!(whole_fail, 0);
}

/// Every refined walk, at every scale, reads at least the exact max over covered weighted posts,
/// and never claims whole when an exact weighted post is uncovered.
#[test]
fn every_walk_bounds_the_posts_that_carry_weight_on_adversarial_legs() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ChunkCache::new(64 << 20);
    let mut rng = Rng(0x0bad_cafe_f00d_0001);
    let s = f64::from(BLOCK_POSTS);
    let (mut legs_n, mut whole_exact, mut whole_ref) = (0, 0, 0);
    for (case, voids) in [0.0005, 0.002, 0.00005].into_iter().enumerate() {
        let name = format!("bound{case}");
        let path = fuzz_raster(dir.path(), &name, &mut rng, 16, (16, 16), voids);
        let (w, h) = (256.0, 256.0);
        let mut extents = fuzz_extents(&mut rng, w, h);
        extents.truncate(4);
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
            let mut legs: Vec<((f64, f64), (f64, f64))> = Vec::new();
            for i in 0..8 {
                let o = s * f64::from(i);
                legs.push(((o, o), (o + 3.0 * s, o + 3.0 * s)));
                legs.push(((o + 3.0 * s, o), (o, o + 3.0 * s)));
                legs.push(((0.0, o), (w - 1.0, o)));
                legs.push(((0.0, o - 1.0), (w - 1.0, o - 1.0)));
                legs.push(((0.0, o + 1.0), (w - 1.0, o + 1.0)));
                legs.push(((o, 0.0), (o, h - 1.0)));
                legs.push(((o + 1.0, 0.0), (o + 1.0, h - 1.0)));
                legs.push(((o, 0.0), (o + 2.0 * s, s)));
                legs.push(((o + 0.3, o + 0.3), (o + 0.31, o + 0.32)));
                legs.push(((o + s - 0.0001, o + 5.0), (o + s + 0.0001, o + 5.0002)));
                legs.push(((-5.0, -5.0), (w + 5.0, h + 5.0)));
                legs.push(((-1.0, o + 0.5), (w, o + 0.5)));
                legs.push(((w - 1.0, 0.0), (w - 1.0 + 0.5, h - 1.0)));
                legs.push(((w - 0.5, 3.0), (w - 0.5, h - 3.0)));
                legs.push(((-0.5, 3.0), (-0.5, h - 3.0)));
            }
            for _ in 0..300 {
                let mut pick = || (rng.unit() * (w + 4.0) - 2.0, rng.unit() * (h + 4.0) - 2.0);
                legs.push((pick(), pick()));
            }
            for (a, b) in legs {
                let Some(walk) = layer.plan(at(a, FUZZ_STEP), at(b, FUZZ_STEP), usize::MAX, &mut {
                    usize::MAX
                }) else {
                    continue;
                };
                let (ea, eb) = walk.ends;
                let exact = weighted_posts(ea, eb, 0.0, 1.0);
                let mut max: Option<f64> = None;
                let mut all = !walk.clipped;
                for post in exact {
                    match layer.post(&cache, post) {
                        Some(hh) => max = Some(max.map_or(hh, |m: f64| m.max(hh))),
                        None => all = false,
                    }
                }
                legs_n += 1;
                whole_exact += usize::from(all && max.is_some());
                for scale in 0..=layer.pyramid.levels() {
                    for refine in [true, false] {
                        if scale == 0 && !refine {
                            continue;
                        }
                        let one = Walk {
                            ends: walk.ends,
                            clipped: walk.clipped,
                            choices: vec![Choice {
                                scale,
                                refine,
                                visits: 0,
                            }],
                            chosen: 0,
                        };
                        let (got, whole) = reached(layer.cover(&cache, &one));
                        let tag = format!("case {case} {a:?}->{b:?} scale {scale} refine {refine}");
                        if let Some(m) = max {
                            assert!(got.is_some_and(|g| g >= m), "{tag}: {got:?} < {m}");
                        }
                        assert!(!whole || all, "{tag}: whole but exact uncovered");
                        if refine && scale == layer.pyramid.levels() {
                            whole_ref += usize::from(whole);
                        }
                    }
                }
            }
        }
    }
    eprintln!("legs {legs_n} whole exact {whole_exact} whole refined-top {whole_ref}");
    assert!(legs_n > 3000);
}

#[test]
fn older_layers_are_read_until_a_dsm_covers_the_whole_leg() {
    let dir = tempfile::tempdir().unwrap();
    let step_lat = 1.0 / 111_320.0;
    let cache = ChunkCache::new(1 << 20);
    let src = TerrainSource::WorldPackageDsm;
    // Leg runs (40.5,40.5)->(90.5,40.5). Void on the leg at (60,41) in the newer DSM.
    let leg = [(at((40.5, 40.5), step_lat), at((90.5, 40.5), step_lat))];
    for budget in [
        WalkBudget {
            leg: 10,
            path: 10,
            plan: usize::MAX,
        },
        WalkBudget {
            leg: 30,
            path: 30,
            plan: usize::MAX,
        },
        WalkBudget {
            leg: 10_000,
            path: 100_000,
            plan: usize::MAX,
        },
        WalkBudget {
            leg: 0,
            path: 0,
            plan: usize::MAX,
        },
    ] {
        let layers = Layers(vec![
            small(
                dir.path(),
                &format!("newer{}", budget.leg),
                50.0,
                Some((60, 41)),
            ),
            small(dir.path(), &format!("older{}", budget.leg), 70.0, None),
        ]);
        let got = layers.ceilings(&cache, &leg, budget);
        // A budget that affords no walk takes the plain walk over the one block of the top
        // level, which reaches past the raster.
        let older = if budget.leg == 0 {
            PackageCeiling::WithGlo30(Some((70.0, src)))
        } else {
            PackageCeiling::Whole((70.0, src))
        };
        assert_eq!(got, [older], "{budget:?}");
        // Leg that leaves the raster: never Whole from the first layer.
        let out = [(at((40.5, 40.5), step_lat), at((140.5, 40.5), step_lat))];
        let got = layers.ceilings(&cache, &out, budget);
        assert!(
            matches!(got[0], PackageCeiling::WithGlo30(Some((h, _))) if h >= 70.0),
            "{budget:?} {got:?}"
        );
    }
}

#[test]
fn a_raster_replaced_after_import_builds_its_pyramid_again() {
    let dir = tempfile::tempdir().unwrap();
    let step_lat = 1.0 / 111_320.0;
    let cache = ChunkCache::new(1 << 20);
    let low = small(dir.path(), "dsm", 50.0, None);
    let manifest_sha = sha256_of(&dir.path().join("dsm"));
    small(dir.path(), "high", 80.0, None);
    let path = dir.path().join("dsm");
    let length = std::fs::metadata(&path).unwrap().len();
    std::fs::write(&path, std::fs::read(dir.path().join("high")).unwrap()).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), length);
    let raster = GeoRaster::open(&path).unwrap();
    let replaced = Layers(vec![PackageLayer {
        package: "dsm".into(),
        surface: TerrainSurface::Dsm,
        pyramid: Pyramid::load_or_build(&path, &raster, &manifest_sha, &low.extent).unwrap(),
        raster,
        extent: low.extent.clone(),
    }]);
    let leg = [(at((40.5, 40.5), step_lat), at((90.5, 40.5), step_lat))];
    let blocks = WalkBudget {
        leg: 10,
        path: 10,
        plan: usize::MAX,
    };
    assert_eq!(
        replaced.ceilings(&cache, &leg, blocks),
        [PackageCeiling::Whole((
            80.0,
            TerrainSource::WorldPackageDsm
        ))]
    );
}

/// `tiles` by `tiles` tiles of 256 posts 10 cm apart, flat 50 m but for the middle ones, all but
/// a fourteenth of the tiles on each side, which are void (`lake`) or have a void post every 16
/// posts both ways (`speckled`), so every block there is uncovered and either has no height or
/// must be looked inside down to posts.
fn void_lake(dir: &Path, label: &str, tiles: u32) -> Layers {
    let flat = vec![50.0f32; (TILE * TILE) as usize];
    let void = vec![-32768.0f32; (TILE * TILE) as usize];
    let mut speckled = flat.clone();
    for row in (0..TILE).step_by(16) {
        for col in (0..TILE).step_by(16) {
            speckled[(row * TILE + col) as usize] = -32768.0;
        }
    }
    let kind = match label {
        "lake" => 1,
        "speckled" => 2,
        other => panic!("{other}"),
    };
    let middle = tiles / 14..tiles - tiles / 14;
    let tiff = tiled_geotiff(
        TILE,
        (tiles, tiles),
        STEP_LAT,
        &[flat, void, speckled],
        |tx, ty| {
            if middle.contains(&tx) && middle.contains(&ty) {
                kind
            } else {
                0
            }
        },
    );
    let side = f64::from(TILE * tiles);
    let extent = zigzag_extent(side, side, 20.0, 999, STEP_LAT);
    Layers(vec![layer(dir, label, &tiff, TerrainSurface::Dsm, extent)])
}

/// 499 diagonal legs across a raster of `side` posts.
fn diagonals(side: f64) -> Vec<(LonLat, LonLat)> {
    (0..499)
        .map(|i| {
            let o = f64::from(i % 50);
            let a = at((30.0 + o, 30.0), STEP_LAT);
            (a, at((side - 30.0, side - 30.0 - o), STEP_LAT))
        })
        .collect()
}

#[test]
fn planning_a_path_over_a_void_lake_counts_within_its_budget() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ChunkCache::new(64 << 20);
    let tiles = 16;
    let legs = diagonals(f64::from(TILE * tiles));
    let unlimited = WalkBudget {
        plan: usize::MAX,
        ..WALK_BUDGET
    };
    for label in ["lake", "speckled"] {
        let layers = void_lake(dir.path(), label, tiles);
        let (ceilings, planned) = layers.ceilings_planned(&cache, &legs, WALK_BUDGET);
        let (_, wanted) = layers.ceilings_planned(&cache, &legs, unlimited);
        eprintln!("{label}: planned {planned}, {wanted} without a planning budget");
        assert!(planned <= WALK_BUDGET.plan, "{label} {planned}");
        if label == "speckled" {
            assert!(wanted > WALK_BUDGET.plan, "{wanted}");
        } else {
            assert!(wanted <= WALK_BUDGET.plan, "{wanted}");
        }
        for ceiling in ceilings {
            assert!(
                matches!(ceiling, PackageCeiling::WithGlo30(Some((50.0, _)))),
                "{label} {ceiling:?}"
            );
        }
    }
}

/// Prints how long the ceilings of 499 legs over [`void_lake`] at full size take, and what their
/// planning counted, five runs each. Run in release with `--ignored --nocapture`.
#[test]
#[ignore = "measurement"]
fn void_lake_table() {
    let dir = tempfile::tempdir().unwrap();
    let side = f64::from(TILE * TILES);
    for label in ["lake", "speckled"] {
        let layers = void_lake(dir.path(), label, TILES);
        let cache = ChunkCache::new(64 << 20);
        for (name, legs) in [
            ("survey", survey_near_the_edge(10.0)),
            ("diagonals", diagonals(side)),
        ] {
            let mut times = Vec::new();
            let mut planned = Vec::new();
            let mut falls = Vec::new();
            for _ in 0..5 {
                let started = Instant::now();
                let (ceilings, counted) = layers.ceilings_planned(&cache, &legs, WALK_BUDGET);
                times.push(started.elapsed());
                planned.push(counted);
                falls.push(fall_backs(&ceilings));
            }
            times.sort();
            eprintln!(
                "| {label} | {name} | {:?} | {:?} | {:?} | {:?}..{:?} |",
                planned, falls, times[2], times[0], times[4]
            );
        }
    }
}

#[test]
fn pyramid_blocks_bound_their_posts_past_the_raster_too() {
    let dir = tempfile::tempdir().unwrap();
    let cache = ChunkCache::new(64 << 20);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut checked, mut covered_n) = (0usize, 0usize);
    for (case, (tile, tiles, voids)) in [
        (16u32, (11u32, 9u32), 0.002),
        (16, (7, 13), 0.0),
        (48, (3, 2), 0.01),
        (16, (2, 1), 0.0),
    ]
    .into_iter()
    .enumerate()
    {
        let path = fuzz_raster(
            dir.path(),
            &format!("pb{case}"),
            &mut rng,
            tile,
            tiles,
            voids,
        );
        let raster = GeoRaster::open(&path).unwrap();
        let (w, h) = (raster.width(), raster.height());
        let value = |row: i64, col: i64| -> Option<f64> {
            if row < 0 || col < 0 || row >= i64::from(h) || col >= i64::from(w) {
                return None;
            }
            cache
                .post(&raster, row as u32, col as u32)
                .unwrap()
                .map(f64::from)
                .filter(|v| PLAUSIBLE_AMSL_M.contains(v))
        };
        let mut extents = fuzz_extents(&mut rng, f64::from(w), f64::from(h));
        extents.truncate(6);
        let around = [
            (-1.0, -1.0),
            (f64::from(w), -1.0),
            (f64::from(w), f64::from(h)),
            (-1.0, f64::from(h)),
        ];
        extents.push(ValidPolygon::from_ring(around.map(|p| at(p, FUZZ_STEP)).to_vec()).unwrap());
        for extent in extents {
            let pyramid = Pyramid::build(&raster, &extent).unwrap();
            let ring = extent.ring();
            let inside =
                |row: i64, col: i64| covers(ring, raster.georef().post(row as u32, col as u32));
            let (mut cols, mut rows) = (
                i64::from(w.div_ceil(BLOCK_POSTS)),
                i64::from(h.div_ceil(BLOCK_POSTS)),
            );
            for level in 0..pyramid.levels() {
                let size = i64::from(Pyramid::block_posts(level));
                for br in -1..=rows {
                    for bc in -1..=cols {
                        let block = pyramid.block(level, bc, br);
                        let past = br < 0 || bc < 0 || br >= rows || bc >= cols;
                        if past {
                            assert!(!block.covered(), "past the raster covered");
                        }
                        checked += 1;
                        let mut all = true;
                        for row in br * size - 1..=br * size + size + 1 {
                            for col in bc * size - 1..=bc * size + size + 1 {
                                match value(row, col) {
                                    Some(v) if inside(row, col) => {
                                        let hi = block.highest().unwrap_or(f64::NEG_INFINITY);
                                        assert!(
                                            hi >= v,
                                            "case {case} level {level} ({bc},{br}) {hi} < {v}"
                                        );
                                    }
                                    _ => all = false,
                                }
                            }
                        }
                        if block.covered() {
                            covered_n += 1;
                            assert!(
                                all,
                                "case {case} level {level} ({bc},{br}) covered with an uncovered post"
                            );
                        }
                    }
                }
                (cols, rows) = ((cols + 1) / 2, (rows + 1) / 2);
            }
        }
    }
    eprintln!("blocks {checked} covered {covered_n}");
    assert!(covered_n > 0);
}
