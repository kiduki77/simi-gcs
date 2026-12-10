//! The raster reader against what the old backend read from the same files with rasterio
//! (`parity/fixtures/terrain/elevations.json`), and the chunk cache's byte budget.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use simi_geo::LonLat;
use simi_geo::raster::{Bounds, ChunkCache, GeoRaster, Grid};

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Case {
    Nearest {
        tile: String,
        lat: f64,
        lon: f64,
        elevation_m: Option<f64>,
    },
    Post {
        tile: String,
        lat: f64,
        lon: f64,
        row: u32,
        col: u32,
        elevation_m: Option<f64>,
    },
    Grid {
        south: f64,
        west: f64,
        north: f64,
        east: f64,
        resolution_m: f64,
        cells: u32,
        cols: u32,
        rows: u32,
    },
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../parity/fixtures/terrain")
}

fn read(cache: &ChunkCache, raster: &GeoRaster, row: u32, col: u32) -> Option<f64> {
    cache.post(raster, row, col).unwrap().map(f64::from)
}

#[test]
fn raster_matches_python() {
    let text = std::fs::read_to_string(fixtures().join("elevations.json")).unwrap();
    let fixture: Fixture = serde_json::from_str(&text).unwrap();
    let mut rasters = std::collections::HashMap::new();
    let cache = ChunkCache::new(1 << 20);
    let mut counts = [0; 3];
    for case in fixture.cases {
        match case {
            Case::Nearest {
                tile,
                lat,
                lon,
                elevation_m,
            } => {
                let raster = rasters
                    .entry(tile.clone())
                    .or_insert_with(|| GeoRaster::open(&fixtures().join(&tile)).unwrap());
                let (row, col) = raster.nearest_post(LonLat { lon, lat }).unwrap();
                assert_eq!(
                    read(&cache, raster, row, col),
                    elevation_m,
                    "{tile} {lat},{lon}"
                );
                counts[0] += 1;
            }
            Case::Post {
                tile,
                lat,
                lon,
                row,
                col,
                elevation_m,
            } => {
                let raster = rasters
                    .entry(tile.clone())
                    .or_insert_with(|| GeoRaster::open(&fixtures().join(&tile)).unwrap());
                let post = raster.georef().post(row, col);
                assert!((post.lon - lon).abs() < 1e-9 && (post.lat - lat).abs() < 1e-9);
                assert_eq!(raster.nearest_post(LonLat { lon, lat }), Some((row, col)));
                assert_eq!(
                    read(&cache, raster, row, col),
                    elevation_m,
                    "{tile} {row},{col}"
                );
                counts[1] += 1;
            }
            Case::Grid {
                south,
                west,
                north,
                east,
                resolution_m,
                cells,
                cols,
                rows,
            } => {
                let bounds = Bounds {
                    south,
                    west,
                    north,
                    east,
                };
                let grid = Grid::new(bounds, resolution_m, cells);
                assert_eq!((grid.cols, grid.rows), (cols, rows), "{bounds:?}");
                counts[2] += 1;
            }
        }
    }
    assert_eq!(counts, [600, 3127, 100]);
}

#[test]
fn glo30_layout_puts_the_first_post_on_the_whole_degree() {
    let raster = GeoRaster::open(&fixtures().join("glo30_N37E127.tif")).unwrap();
    let georef = raster.georef();
    assert_eq!((raster.width(), raster.height()), (40, 40));
    assert!((georef.west_post_lon - 127.0).abs() < 1e-12);
    assert!((georef.north_post_lat - 38.0).abs() < 1e-12);
    assert_eq!(raster.nodata(), None);
    let area = GeoRaster::open(&fixtures().join("area_lzw_nodata.tif")).unwrap();
    assert!((area.georef().west_post_lon - 127.3002).abs() < 1e-12);
    assert!((area.georef().north_post_lat - 36.51985).abs() < 1e-12);
    assert_eq!(area.nodata(), Some(-32768.0));
}

#[test]
fn chunk_cache_never_holds_more_than_its_budget() {
    let raster = GeoRaster::open(&fixtures().join("glo30_N37E127.tif")).unwrap();
    let chunk_bytes = 16 * 16 * 4;
    let cache = ChunkCache::new(2 * chunk_bytes);
    let full = ChunkCache::new(1 << 20);
    for row in 0..40 {
        for col in 0..40 {
            assert_eq!(
                cache.post(&raster, row, col).unwrap(),
                full.post(&raster, row, col).unwrap()
            );
            assert!(cache.resident_bytes() <= 2 * chunk_bytes);
        }
    }
    // Nine 16 by 16 chunks, the edge ones narrower.
    assert_eq!(full.resident_bytes(), 40 * 40 * 4);
    let tiny = ChunkCache::new(chunk_bytes - 1);
    assert_eq!(
        tiny.post(&raster, 0, 0).unwrap(),
        full.post(&raster, 0, 0).unwrap()
    );
    assert_eq!(tiny.resident_bytes(), 0);
}

#[test]
fn chunks_hold_every_post_once_as_the_cache_reads_it() {
    let cache = ChunkCache::new(1 << 20);
    for name in ["glo30_N37E127.tif", "area_lzw_nodata.tif"] {
        let raster = GeoRaster::open(&fixtures().join(name)).unwrap();
        let mut seen = vec![0u8; raster.width() as usize * raster.height() as usize];
        for index in 0..raster.chunk_count() {
            let chunk = raster.chunk(index).unwrap();
            for (i, &value) in chunk.posts.iter().enumerate() {
                let i = u32::try_from(i).unwrap();
                let (row, col) = (
                    chunk.first_row + i / chunk.width,
                    chunk.first_col + i % chunk.width,
                );
                seen[(row * raster.width() + col) as usize] += 1;
                let value = Some(value).filter(|v| !v.is_nan());
                assert_eq!(value, cache.post(&raster, row, col).unwrap(), "{name}");
            }
        }
        assert!(seen.iter().all(|&n| n == 1), "{name}");
    }
}

/// A one-row GeoTIFF of `values` at 37.5N 127E.
fn one_row<C>(name: &str, values: &[C::Inner], nodata: &str) -> PathBuf
where
    C: tiff::encoder::colortype::ColorType,
    [C::Inner]: tiff::encoder::TiffValue,
{
    use tiff::encoder::TiffEncoder;
    use tiff::tags::Tag;
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let mut encoder = TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
    let width = u32::try_from(values.len()).unwrap();
    let mut image = encoder.new_image::<C>(width, 1).unwrap();
    let tags = image.encoder();
    tags.write_tag(Tag::ModelPixelScaleTag, &[0.001, 0.001, 0.0][..])
        .unwrap();
    tags.write_tag(
        Tag::ModelTiepointTag,
        &[0.0, 0.0, 0.0, 127.0, 37.5, 0.0][..],
    )
    .unwrap();
    let keys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 2, 2048, 0, 1, 4326];
    tags.write_tag(Tag::GeoKeyDirectoryTag, &keys[..]).unwrap();
    tags.write_tag(Tag::GdalNodata, nodata).unwrap();
    image.write_data(values).unwrap();
    path
}

#[test]
fn nodata_is_matched_in_the_band_type() {
    use tiff::encoder::colortype::{Gray32Float, GrayI32};
    let cache = ChunkCache::new(1 << 20);

    // 0.1 is not exact in f32: the fill is 0.1f32, never the f64 0.1.
    let raster = GeoRaster::open(&one_row::<Gray32Float>(
        "nodata_f32.tif",
        &[0.1, 0.2],
        "0.1",
    ))
    .unwrap();
    assert_eq!(read(&cache, &raster, 0, 0), None);
    assert_eq!(read(&cache, &raster, 0, 1), Some(f64::from(0.2_f32)));

    // 16777217 and 16777216 are one f32. Only the integer the tag names is void.
    let cache = ChunkCache::new(1 << 20);
    let raster = GeoRaster::open(&one_row::<GrayI32>(
        "nodata_i32.tif",
        &[16_777_217, 16_777_216],
        "16777217",
    ))
    .unwrap();
    assert_eq!(read(&cache, &raster, 0, 0), None);
    assert_eq!(read(&cache, &raster, 0, 1), Some(16_777_216.0));
}
