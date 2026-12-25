//! Target regions the request check accepts, whatever the cells they come from.

mod common;

use capture_quality::{AssessInput, QualityMap, Weights, assess, plan_reshoot};
use common::*;
use world_api::reshoot::ReshootReason;

/// The full survey's map with cells of the smallest size the weights allow.
fn smallest_cells() -> QualityMap {
    let site = site();
    let targets = targets();
    let mut map = assess(
        &AssessInput {
            captures: &survey(&[]),
            site: &site,
            targets: &targets,
            sfm: None,
            predicted: None,
            weights: Weights::v1(),
        },
        &Flat,
    );
    map.grid.cell_m = Weights::v1().grid.min_cell_m;
    map
}

/// The in-flight analysis keeps judged cells only, so a few gap cells can stand alone. At the
/// smallest cell their rectangle is as narrow as the polygon check allows.
#[test]
fn small_gap_shapes_make_valid_regions() {
    let full = smallest_cells();
    let at: std::collections::HashMap<(u32, u32), usize> = full
        .cells
        .iter()
        .enumerate()
        .map(|(i, c)| ((c.col, c.row), i))
        .collect();
    let shapes: [&[(u32, u32)]; 4] = [
        &[(0, 0)],
        &[(0, 0), (1, 0)],
        &[(0, 0), (0, 1)],
        &[(0, 0), (1, 0), (1, 1), (2, 1), (2, 2), (3, 2)],
    ];
    let (mut planned, mut refused) = (0, Vec::new());
    for (n, shape) in shapes.iter().enumerate() {
        for start in (0..full.cells.len()).step_by(37) {
            let (col, row) = (full.cells[start].col, full.cells[start].row);
            let mut map = full.clone();
            for (dc, dr) in shape.iter() {
                if let Some(&i) = at.get(&(col + dc, row + dr)) {
                    let cell = &mut map.cells[i];
                    cell.views = 0;
                    cell.score = 0.0;
                    cell.reasons = vec![ReshootReason::Gap];
                }
            }
            let Some(request) = plan_reshoot(&map, &Flat, &budget(), &header(), Weights::v1())
            else {
                continue;
            };
            planned += 1;
            if let Err(error) = world_api::reshoot::check(&request) {
                refused.push((n, start, error));
            }
        }
    }
    assert!(planned > 100, "only {planned} small gaps planned");
    assert!(refused.is_empty(), "{} refused: {refused:?}", refused.len());
}
