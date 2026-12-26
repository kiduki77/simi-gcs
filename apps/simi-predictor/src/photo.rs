//! A photo as the networks take it: decoded to RGB in [0, 1], scaled by area averaging until it
//! covers the run's size, and cut to that size about its centre.

use std::path::Path;

use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// The patch edge of DINOv2 and Pi3X.
pub const PATCH: usize = 14;
const MAX_EDGE: usize = 1 << 15;

/// Planar RGB `[3, height, width]` in [0, 1].
#[derive(Debug, Clone, PartialEq)]
pub struct Planar {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
}

/// The size every photo of a run is made: the first photo's long edge scaled to `long_edge_px`,
/// each edge cut down to whole patches.
pub fn run_size(width: usize, height: usize, long_edge_px: u32) -> (usize, usize) {
    let scale = f64::from(long_edge_px) / width.max(height) as f64;
    let cut = |edge: usize| round(edge as f64 * scale) / PATCH * PATCH;
    (cut(width), cut(height))
}

fn round(x: f64) -> usize {
    (x + 0.5).floor() as usize
}

/// The width and height a JPEG declares.
pub fn dimensions(bytes: &[u8]) -> Result<(usize, usize), String> {
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options());
    decoder
        .decode_headers()
        .map_err(|error| error.to_string())?;
    decoder
        .dimensions()
        .ok_or_else(|| "no dimensions".to_owned())
}

fn options() -> DecoderOptions {
    DecoderOptions::default()
        .set_max_width(MAX_EDGE)
        .set_max_height(MAX_EDGE)
        .jpeg_set_out_colorspace(ColorSpace::RGB)
}

/// Reads and decodes `path`, then scales it to cover `width` x `height` and cuts it to them.
pub fn load(path: &Path, width: usize, height: usize) -> Result<Planar, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(&bytes[..]), options());
    let pixels = decoder.decode().map_err(|error| error.to_string())?;
    let (w0, h0) = decoder
        .dimensions()
        .ok_or_else(|| "no dimensions".to_owned())?;
    if pixels.len() != w0 * h0 * 3 {
        return Err(format!("{} bytes for {w0}x{h0} RGB", pixels.len()));
    }
    Ok(cover(&pixels, w0, h0, width, height))
}

/// Interleaved RGB bytes of `w0` x `h0`, scaled by area averaging to cover `width` x `height`
/// and cut to them about the centre.
pub fn cover(pixels: &[u8], w0: usize, h0: usize, width: usize, height: usize) -> Planar {
    let scale = (width as f64 / w0 as f64).max(height as f64 / h0 as f64);
    let (wr, hr) = (
        round(w0 as f64 * scale).max(width),
        round(h0 as f64 * scale).max(height),
    );
    let (left, top) = ((wr - width) / 2, (hr - height) / 2);
    let columns = &area_weights(w0, wr)[left..left + width];
    let rows = &area_weights(h0, hr)[top..top + height];
    let mut data = vec![0f32; 3 * width * height];
    let mut line = vec![0f32; 3 * width];
    for (y, row_taps) in rows.iter().enumerate() {
        let mut out = vec![0f32; 3 * width];
        for &(sy, wy) in row_taps {
            let source = &pixels[sy * w0 * 3..(sy + 1) * w0 * 3];
            for (x, taps) in columns.iter().enumerate() {
                let mut rgb = [0f32; 3];
                for &(sx, wx) in taps {
                    for c in 0..3 {
                        rgb[c] += wx * f32::from(source[sx * 3 + c]);
                    }
                }
                line[x * 3..x * 3 + 3].copy_from_slice(&rgb);
            }
            for (o, l) in out.iter_mut().zip(&line) {
                *o += wy * l;
            }
        }
        for x in 0..width {
            for c in 0..3 {
                data[(c * height + y) * width + x] = out[x * 3 + c] / 255.0;
            }
        }
    }
    Planar {
        width,
        height,
        data,
    }
}

/// For each of `dst` cells over `src` samples: the samples it covers and the fraction of the cell
/// each covers.
pub fn area_weights(src: usize, dst: usize) -> Vec<Vec<(usize, f32)>> {
    let scale = src as f64 / dst as f64;
    (0..dst)
        .map(|i| {
            let (start, end) = (i as f64 * scale, (i + 1) as f64 * scale);
            let first = start.floor() as usize;
            let last = (end.ceil() as usize).min(src);
            (first..last)
                .filter_map(|j| {
                    let overlap = end.min(j as f64 + 1.0) - start.max(j as f64);
                    (overlap > 0.0).then(|| (j, (overlap / scale) as f32))
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_size_cuts_to_whole_patches() {
        assert_eq!(run_size(5472, 3078, 518), (518, 280));
        assert_eq!(run_size(5472, 3648, 518), (518, 336));
        assert_eq!(run_size(3078, 5472, 392), (210, 392));
    }

    #[test]
    fn area_weights_cover_each_cell_once() {
        for (src, dst) in [(10, 3), (5472, 518), (7, 7)] {
            for taps in area_weights(src, dst) {
                let total: f32 = taps.iter().map(|(_, w)| w).sum();
                assert!((total - 1.0).abs() < 1e-5, "{src}->{dst}: {total}");
            }
        }
    }

    #[test]
    fn cover_averages_and_cuts_about_the_centre() {
        // 6x2 photo in three bands, black, grey and white; covered at 3x1, then cut to 1x1.
        let mut pixels = Vec::new();
        for _ in 0..2 {
            for x in 0..6 {
                let v = [0, 128, 255][x / 2];
                pixels.extend([v, v, v]);
            }
        }
        let third = cover(&pixels, 6, 2, 3, 1);
        assert_eq!(third.data[..3], [0.0, 128.0 / 255.0, 1.0]);
        let middle = cover(&pixels, 6, 2, 1, 1);
        assert_eq!(middle.data, vec![128.0 / 255.0; 3]);
    }
}
