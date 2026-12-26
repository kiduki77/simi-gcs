//! Which photos Pi3X sees together, and which chunk scores a region.
//!
//! The split is upstream's `spatial_groups` (`reconstruction/runner.py`) with the rung's chunk
//! size for its 30: the camera positions are halved along their principal horizontal axis until
//! a part has at most `size` photos, and each part is filled up to `size` with the photos
//! nearest its mean. Upstream halves along the longer of east and north; on flight lines that
//! run diagonally that cuts one line from the next, and a chunk of a few photos along one line
//! cannot be placed (`geometry::umeyama`). A region is scored in the chunk whose own part holds
//! the camera nearest to it across the ground.

/// One chunk: its own photos first, then the ones that fill it, as indices into the positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub core: Vec<usize>,
    pub views: Vec<usize>,
}

/// The chunks over camera positions `xy`, each of `min(size, xy.len())` photos.
pub fn chunks(xy: &[[f64; 2]], size: usize) -> Vec<Chunk> {
    let size = size.max(1);
    let mut leaves = Vec::new();
    split(xy, (0..xy.len()).collect(), size, &mut leaves);
    leaves
        .into_iter()
        .map(|core| {
            let n = core.len() as f64;
            let mean = core
                .iter()
                .fold([0.0, 0.0], |m, i| [m[0] + xy[*i][0], m[1] + xy[*i][1]]);
            let mean = [mean[0] / n, mean[1] / n];
            let mut nearby: Vec<usize> = (0..xy.len()).collect();
            nearby.sort_by(|a, b| distance(xy[*a], mean).total_cmp(&distance(xy[*b], mean)));
            nearby.truncate((3 * size).min(xy.len()));
            let mut views = core.clone();
            for index in nearby {
                if views.len() >= size {
                    break;
                }
                if !core.contains(&index) {
                    views.push(index);
                }
            }
            Chunk { core, views }
        })
        .collect()
}

fn split(xy: &[[f64; 2]], mut indices: Vec<usize>, size: usize, leaves: &mut Vec<Vec<usize>>) {
    if indices.len() <= size {
        leaves.push(indices);
        return;
    }
    let axis = principal_axis(xy, &indices);
    let along = |i: &usize| xy[*i][0] * axis[0] + xy[*i][1] * axis[1];
    indices.sort_by(|a, b| along(a).total_cmp(&along(b)));
    let second = indices.split_off(indices.len() / 2);
    split(xy, indices, size, leaves);
    split(xy, second, size, leaves);
}

/// The unit direction of the positions' largest spread.
fn principal_axis(xy: &[[f64; 2]], indices: &[usize]) -> [f64; 2] {
    let n = indices.len() as f64;
    let mean = |k: usize| indices.iter().map(|i| xy[*i][k]).sum::<f64>() / n;
    let (mx, my) = (mean(0), mean(1));
    let (mut a, mut b, mut c) = (0.0, 0.0, 0.0);
    for i in indices {
        let (dx, dy) = (xy[*i][0] - mx, xy[*i][1] - my);
        a += dx * dx;
        b += dx * dy;
        c += dy * dy;
    }
    let angle = 0.5 * (2.0 * b).atan2(a - c);
    [angle.cos(), angle.sin()]
}

fn distance(a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// The chunk that scores a region at `at`: the one whose core holds the nearest camera.
pub fn chunk_of(chunks: &[Chunk], xy: &[[f64; 2]], at: [f64; 2]) -> Option<usize> {
    let nearest =
        (0..xy.len()).min_by(|a, b| distance(xy[*a], at).total_cmp(&distance(xy[*b], at)))?;
    chunks
        .iter()
        .position(|chunk| chunk.core.contains(&nearest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_photo_is_in_one_core_and_every_chunk_is_full() {
        let xy: Vec<[f64; 2]> = (0..23)
            .map(|i| [f64::from(i % 6) * 10.0, f64::from(i / 6) * 25.0])
            .collect();
        let chunks = chunks(&xy, 4);
        let mut cores: Vec<usize> = chunks.iter().flat_map(|c| c.core.clone()).collect();
        cores.sort_unstable();
        assert_eq!(cores, (0..23).collect::<Vec<_>>());
        for chunk in &chunks {
            assert_eq!(chunk.views.len(), 4);
            assert!(chunk.core.len() <= 4);
            assert_eq!(chunk.views[..chunk.core.len()], chunk.core[..]);
        }
        let few = super::chunks(&xy[..3], 8);
        assert_eq!(few.len(), 1);
        assert_eq!(few[0].views, [0, 1, 2]);
    }

    #[test]
    fn chunks_of_diagonal_flight_lines_span_both_lines() {
        // Two lines 25 m apart running south-south-east, eight photos 15 m apart on each.
        let (along, across) = ([0.4, -0.92], [0.92, 0.4]);
        let xy: Vec<[f64; 2]> = (0..16)
            .map(|i| {
                let (line, step) = (f64::from(i / 8) * 25.0, f64::from(i % 8) * 15.0);
                [
                    along[0] * step + across[0] * line,
                    along[1] * step + across[1] * line,
                ]
            })
            .collect();
        for chunk in chunks(&xy, 4) {
            let lines: Vec<usize> = chunk.views.iter().map(|i| i / 8).collect();
            assert!(
                lines.contains(&0) && lines.contains(&1),
                "{:?} spans both lines",
                chunk.views
            );
        }
    }

    #[test]
    fn a_region_goes_to_the_core_of_its_nearest_camera() {
        let xy = [[0.0, 0.0], [10.0, 0.0], [100.0, 0.0], [110.0, 0.0]];
        let chunks = chunks(&xy, 2);
        let far = chunk_of(&chunks, &xy, [104.0, 3.0]).unwrap();
        assert!(chunks[far].core.contains(&2));
        assert_eq!(chunk_of(&chunks, &[], [0.0, 0.0]), None);
    }
}
