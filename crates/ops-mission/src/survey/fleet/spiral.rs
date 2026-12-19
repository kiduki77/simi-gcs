//! IAMSAR expanding square search (old `expanding_square_search.py`): legs of S, S, 2S, 2S ...
//! outward from the datum, north, east, south, west. The first leg starts half a spacing south of
//! the datum, or the strip behind it stays unseen when the frame is shorter than the spacing.
//! Several vehicles cut the spiral by length and take it from the inside out; time separates them
//! at the seams.

use super::geom::{Xy, dist, xy};

const DIRECTIONS: [(f64, f64); 4] = [(0.0, 1.0), (1.0, 0.0), (0.0, -1.0), (-1.0, 0.0)];

pub(crate) fn expanding_square(center: Xy, spacing_m: f64, half_size_m: f64) -> Vec<Xy> {
    if spacing_m <= 0.0 || half_size_m <= 0.0 {
        return vec![center];
    }
    let limit = half_size_m + spacing_m / 2.0;
    let (cx, cy) = (center.x, center.y);
    let (mut x, mut y) = (cx, cy);
    let mut points = vec![xy(cx, cy - spacing_m / 2.0)];
    let mut k = 0usize;
    loop {
        let (dx, dy) = DIRECTIONS[k % 4];
        let length = (k / 2 + 1) as f64 * spacing_m;
        let (nx, ny) = (x + dx * length, y + dy * length);
        if (nx - cx).abs().max((ny - cy).abs()) > limit {
            let done = if dx != 0.0 {
                (x - cx) * dx
            } else {
                (y - cy) * dy
            };
            let reach = length.min(limit - done);
            if reach > 1e-6 {
                points.push(xy(x + dx * reach, y + dy * reach));
            }
            return points;
        }
        x = nx;
        y = ny;
        points.push(xy(x, y));
        k += 1;
    }
}

pub(crate) fn split_by_length(path: &[Xy], parts: usize) -> Vec<Vec<Xy>> {
    if parts <= 1 {
        return vec![path.to_vec()];
    }
    let lengths: Vec<f64> = path.windows(2).map(|w| dist(w[0], w[1])).collect();
    let total: f64 = lengths.iter().fold(0.0, |a, b| a + b);
    let cuts: Vec<f64> = (1..parts)
        .map(|k| total * k as f64 / parts as f64)
        .collect();
    let mut pieces = Vec::new();
    let mut current = vec![path[0]];
    let mut walked = 0.0;
    let mut cut_iter = cuts.into_iter();
    let mut cut = cut_iter.next();
    for (w, &length) in path.windows(2).zip(&lengths) {
        let (a, b) = (w[0], w[1]);
        while let Some(c) = cut {
            if !(length > 0.0 && walked + length >= c) {
                break;
            }
            let t = (c - walked) / length;
            let point = xy(a.x + t * (b.x - a.x), a.y + t * (b.y - a.y));
            current.push(point);
            pieces.push(std::mem::replace(&mut current, vec![point]));
            cut = cut_iter.next();
        }
        if current[current.len() - 1] != b {
            current.push(b);
        }
        walked += length;
    }
    pieces.push(current);
    pieces
}
