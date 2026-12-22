//! The binary image operations the old ledger took from OpenCV 5.0, with OpenCV's border rules and
//! label order, so an area here is the area it read: the elliptic structuring element, a closing,
//! and 8-connected components with their bounding boxes.

use crate::judgment::geometry::Window;

/// Per kernel row (top to bottom), the half width of its run of ones around the centre column, as
/// `cv::getStructuringElement(MORPH_ELLIPSE, (size, size))` draws it. `size` is odd.
pub fn ellipse(size: usize) -> Vec<usize> {
    let r = size / 2;
    let inv_r2 = if r == 0 { 0.0 } else { 1.0 / (r * r) as f64 };
    (0..size)
        .map(|i| {
            let dy = i as f64 - r as f64;
            let dx =
                (r as f64 * ((r as f64 * r as f64 - dy * dy) * inv_r2).sqrt()).round_ties_even();
            (dx as usize).min(r)
        })
        .collect()
}

/// Dilation then erosion with OpenCV's default border: off the image counts as background for the
/// dilation and as foreground for the erosion.
pub fn close(cells: &[bool], nx: usize, ny: usize, kernel: &[usize]) -> Vec<bool> {
    let dilated = sweep(cells, nx, ny, kernel, false);
    sweep(&dilated, nx, ny, kernel, true)
}

/// Dilation (`erode == false`: any kernel cell set) or erosion (every kernel cell set). Each kernel
/// row is one run, so a prefix count per image row answers it in constant time.
fn sweep(cells: &[bool], nx: usize, ny: usize, kernel: &[usize], erode: bool) -> Vec<bool> {
    let r = kernel.len() / 2;
    // Per row, how many cells before each column differ from the value the operation looks for.
    let counted = |value: bool| -> Vec<Vec<usize>> {
        cells
            .chunks(nx)
            .map(|row| {
                let mut prefix = Vec::with_capacity(nx + 1);
                prefix.push(0);
                for &cell in row {
                    prefix.push(prefix.last().unwrap_or(&0) + usize::from(cell == value));
                }
                prefix
            })
            .collect()
    };
    // Dilation looks for a set cell in reach, erosion for an unset one.
    let prefix = counted(!erode);
    let mut out = vec![erode; cells.len()];
    for y in 0..ny {
        for x in 0..nx {
            let hit = kernel.iter().enumerate().any(|(i, &half)| {
                let Some(row) = (y + i).checked_sub(r).filter(|&row| row < ny) else {
                    return false;
                };
                let (from, to) = (x.saturating_sub(half), (x + half + 1).min(nx));
                prefix[row][to] > prefix[row][from]
            });
            out[y * nx + x] = hit != erode;
        }
    }
    out
}

/// One 8-connected component: its bounding box and its cells in that box.
pub struct Component {
    pub window: Window,
    pub cells: Vec<bool>,
}

/// 8-connected components in `cv::connectedComponentsWithStats` label order. OpenCV's block
/// scanners visit 2×2 blocks row pair by row pair, so labels follow each component's first block
/// in that order, not its first cell in plain raster order.
pub fn components(cells: &[bool], nx: usize, ny: usize) -> Vec<Component> {
    let mut seen = vec![false; cells.len()];
    let mut found = Vec::new();
    let mut stack = Vec::new();
    for by in (0..ny).step_by(2) {
        for bx in (0..nx).step_by(2) {
            for (y, x) in [(by, bx), (by, bx + 1), (by + 1, bx), (by + 1, bx + 1)] {
                if y >= ny || x >= nx || !cells[y * nx + x] || seen[y * nx + x] {
                    continue;
                }
                seen[y * nx + x] = true;
                stack.push((y, x));
                let mut members = Vec::new();
                while let Some((y, x)) = stack.pop() {
                    members.push((y, x));
                    for yy in y.saturating_sub(1)..(y + 2).min(ny) {
                        for xx in x.saturating_sub(1)..(x + 2).min(nx) {
                            let c = yy * nx + xx;
                            if cells[c] && !seen[c] {
                                seen[c] = true;
                                stack.push((yy, xx));
                            }
                        }
                    }
                }
                found.push(boxed(&members));
            }
        }
    }
    found
}

fn boxed(members: &[(usize, usize)]) -> Component {
    let rows = members.iter().map(|m| m.0);
    let cols = members.iter().map(|m| m.1);
    let (r0, r1) = (rows.clone().min().unwrap_or(0), rows.max().unwrap_or(0) + 1);
    let (c0, c1) = (cols.clone().min().unwrap_or(0), cols.max().unwrap_or(0) + 1);
    let width = c1 - c0;
    let mut cells = vec![false; (r1 - r0) * width];
    for &(y, x) in members {
        cells[(y - r0) * width + x - c0] = true;
    }
    Component {
        window: Window {
            rows: r0..r1,
            cols: c0..c1,
        },
        cells,
    }
}
