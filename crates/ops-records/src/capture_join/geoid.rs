//! EGM2008 geoid undulation over Korea (`data/egm2008_kr_2_5min.bin`, provenance in
//! `data/egm2008_kr_2_5min.md`), bilinear between 2.5' nodes.

const GRID: &[u8] = include_bytes!("../../data/egm2008_kr_2_5min.bin");
const SOUTH_DEG: f64 = 32.0;
const NORTH_DEG: f64 = 40.0;
const WEST_DEG: f64 = 123.0;
const EAST_DEG: f64 = 132.0;
const STEPS_PER_DEGREE: f64 = 24.0;
const ROWS: usize = 193;
const COLS: usize = 217;

const _: () = assert!(GRID.len() == ROWS * COLS * 2);

fn node_m(row: usize, col: usize) -> f64 {
    let at = (row * COLS + col) * 2;
    f64::from(i16::from_le_bytes([GRID[at], GRID[at + 1]])) / 100.0
}

/// EGM2008 geoid undulation N in metres at the point, `None` outside the Korea grid.
pub fn geoid_undulation_m(lat_deg: f64, lon_deg: f64) -> Option<f64> {
    let inside =
        (SOUTH_DEG..=NORTH_DEG).contains(&lat_deg) && (WEST_DEG..=EAST_DEG).contains(&lon_deg);
    if !inside {
        return None;
    }
    let y = (lat_deg - SOUTH_DEG) * STEPS_PER_DEGREE;
    let x = (lon_deg - WEST_DEG) * STEPS_PER_DEGREE;
    let row = (y.floor() as usize).min(ROWS - 2);
    let col = (x.floor() as usize).min(COLS - 2);
    let (fy, fx) = (y - row as f64, x - col as f64);
    let south = node_m(row, col) * (1.0 - fx) + node_m(row, col + 1) * fx;
    let north = node_m(row + 1, col) * (1.0 - fx) + node_m(row + 1, col + 1) * fx;
    Some(south * (1.0 - fy) + north * fy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes_read_back_and_the_corners_are_inside() {
        assert_eq!(geoid_undulation_m(37.5, 127.0), Some(node_m(132, 96)));
        assert!(geoid_undulation_m(SOUTH_DEG, WEST_DEG).is_some());
        assert!(geoid_undulation_m(NORTH_DEG, EAST_DEG).is_some());
        assert!(geoid_undulation_m(NORTH_DEG + 0.01, EAST_DEG).is_none());
        assert!(geoid_undulation_m(f64::NAN, EAST_DEG).is_none());
    }

    #[test]
    fn between_nodes_is_between_their_values() {
        let (a, b) = (node_m(132, 96), node_m(132, 97));
        let mid = geoid_undulation_m(37.5, 127.0 + 0.5 / STEPS_PER_DEGREE).unwrap();
        assert!((mid - (a + b) / 2.0).abs() < 1e-9);
    }
}
