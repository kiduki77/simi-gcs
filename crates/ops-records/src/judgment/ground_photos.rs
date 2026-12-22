//! Each photo projected through a pinhole onto the terrain: per judgment cell the range of usable
//! observations and of the GSD, the cells each photo saw, and the mean ground under each photo.
//!
//! A cell is seen when its centre, turned into the camera axes, is ahead and inside the field of
//! view. The range widens and narrows the view and the cell height by the pose margin, the
//! position error and the height error sigma_H = hypot(sigma_arm, sigma_terrain). Occlusion is
//! not modelled.
//!
//! Cell heights are `f32` like the old engine's `float32` arrays, and the arithmetic that mixed
//! them with Python floats stays in `f32`: a cell on the edge of a view is then seen or not as it
//! was there.

use std::collections::BTreeMap;

use super::cell_layers::CellGsd;
use super::geometry::{
    CameraAxes, CaptureCamera, HORIZON_MARGIN_DEG, LocalMetricFrame, PrincipalAxisGrid, Region,
    Window, Xy, camera_axes, grid_along, principal_angle, py_hypot, tan_half, window_m2,
};
use super::ground_surface::{
    ArmReference, GroundHeights, GroundSurface, TerrainReading, arm_reference, ground_heights,
    median, read_terrain,
};
use super::material::SortieMaterial;
use super::thresholds::UNKNOWN_RELIEF_RATIO;
use super::vocabulary::CameraPointing;

/// The ground mean under a photo from this many by this many rays over the image.
const FOOTPRINT_RAYS: usize = 5;
const RAY_ITERATIONS: usize = 3;

/// `(sortie order in the group, shutter number)`.
pub type PhotoKey = (usize, u32);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroundPhoto {
    pub sortie: usize,
    pub number: u32,
    /// Frame metres under the camera.
    pub x: f64,
    pub y: f64,
    pub camera_amsl_m: f64,
    pub arm_elevation_m: f64,
    pub axes: CameraAxes,
    pub h_acc_m: f64,
    pub sigma_att_deg: f64,
    pub sigma_arm_m: f64,
    /// Counted as an observation. An unusable photo still shows a photo was there
    /// (`any_upper`).
    pub usable: bool,
}

/// The cells one photo saw nominally; the overlap measures read them.
#[derive(Debug, Clone, PartialEq)]
pub struct PhotoSight {
    pub sortie: usize,
    pub number: u32,
    pub usable: bool,
    pub window: Window,
    /// Row-major in the window.
    pub seen: Vec<bool>,
}

/// Per cell the upper, nominal and lower count of usable photos, and the upper count of every
/// photo.
#[derive(Debug, Clone, PartialEq)]
pub struct CellCounts {
    pub upper: Vec<u16>,
    pub nominal: Vec<u16>,
    pub lower: Vec<u16>,
    pub any_upper: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroundCells {
    pub grid: PrincipalAxisGrid,
    pub inside: Vec<bool>,
    /// Ground height (AMSL) and sigma_terrain at each cell centre. `NaN` off the terrain.
    pub ground_m: Vec<f32>,
    pub sigma_m: Vec<f32>,
    /// Inside the extent with terrain read, and with a filled height among the samples.
    pub terrain_known: Vec<bool>,
    pub terrain_filled: Vec<bool>,
    pub counts: CellCounts,
    /// The smallest GSD (cm) among the usable photos that saw the cell. `None` when no camera
    /// knows its pixel count.
    pub gsd_cm: Option<CellGsd>,
    pub sights: Vec<PhotoSight>,
    /// Cells the projection visited, for the visit budget.
    pub cell_visits: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroundJudgment {
    pub cells: GroundCells,
    /// Per sortie of the group.
    pub arms: Vec<ArmReference>,
    pub terrain: TerrainReading,
}

/// The posed photos of a resumed group (first sortie first) placed on the terrain. Which of them
/// count as observations is not decided yet.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedPhotos {
    pub arms: Vec<ArmReference>,
    pub heights: GroundHeights,
    pub photos: Vec<GroundPhoto>,
}

/// The mean terrain height under a photo. A photo metric's height H is measured above it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FootprintGround {
    pub mean_m: f64,
    /// The error of a height above that mean: hypot(sigma_arm, mean sigma_terrain under the photo).
    pub sigma_h_m: f64,
    pub arm_m: f64,
    /// False when no ray under the photo met known terrain and the arm plane stood in.
    pub known: bool,
}

/// Cameras, pointings and pose sigmas are in sortie order. `None` when any sortie has no arm
/// reference: leaving that sortie's photos out would paint false `no_images`, so the whole group
/// stays on the home plane.
pub fn place_on_ground(
    materials: &[SortieMaterial],
    cameras: &[CaptureCamera],
    pointings: &[CameraPointing],
    frame: &LocalMetricFrame,
    ground: &GroundSurface,
    sigmas_deg: &[f64],
) -> Option<PlacedPhotos> {
    let arms = materials
        .iter()
        .map(|m| arm_reference(m, ground))
        .collect::<Option<Vec<_>>>()?;
    let photos: Vec<GroundPhoto> = materials
        .iter()
        .zip(&arms)
        .enumerate()
        .flat_map(|(sortie, (material, arm))| {
            ground_photos(
                material,
                sortie,
                pointings[sortie],
                frame,
                arm,
                sigmas_deg[sortie],
            )
        })
        .collect();
    let heights = ground_heights(ground.projection().1, half_width(&photos, cameras));
    Some(PlacedPhotos {
        arms,
        heights,
        photos,
    })
}

/// `usable` holds, per sortie, the shutter numbers that count as observations.
pub fn judge_on_ground(
    placed: &PlacedPhotos,
    usable: &[Vec<u32>],
    cameras: &[CaptureCamera],
    frame: &LocalMetricFrame,
    extent: &Region,
    ground: &GroundSurface,
    yaw_unknown: bool,
) -> GroundJudgment {
    let photos: Vec<GroundPhoto> = placed
        .photos
        .iter()
        .map(|p| GroundPhoto {
            usable: usable[p.sortie].contains(&p.number),
            ..*p
        })
        .collect();
    let cells = project_on_ground(
        &photos,
        cameras,
        frame,
        extent,
        &placed.heights,
        yaw_unknown,
    );
    let arms: Vec<Option<ArmReference>> = placed.arms.iter().copied().map(Some).collect();
    let terrain = read_terrain(
        Some(ground),
        &arms,
        &cells.terrain_known,
        &cells.terrain_filled,
    );
    GroundJudgment {
        cells,
        arms: placed.arms.clone(),
        terrain,
    }
}

/// The ground mean under each photo from a grid of rays over the image. The ray grid depends on the
/// field of view, so each camera runs on its own.
pub fn footprint_grounds(
    placed: &PlacedPhotos,
    cameras: &[CaptureCamera],
    frame: &LocalMetricFrame,
) -> BTreeMap<PhotoKey, FootprintGround> {
    let mut found = BTreeMap::new();
    for camera in distinct(cameras.iter().copied()) {
        let photos: Vec<&GroundPhoto> = placed
            .photos
            .iter()
            .filter(|p| cameras[p.sortie] == camera)
            .collect();
        for photo in photos {
            found.insert(
                (photo.sortie, photo.number),
                footprint_ground(&placed.heights, photo, &camera, frame),
            );
        }
    }
    found
}

fn footprint_ground(
    heights: &GroundHeights,
    photo: &GroundPhoto,
    camera: &CaptureCamera,
    frame: &LocalMetricFrame,
) -> FootprintGround {
    let steps: [f64; FOOTPRINT_RAYS] = [-1.0, -0.5, 0.0, 0.5, 1.0];
    let (across, along) = (tan_half(camera.hfov_deg), tan_half(camera.vfov_deg));
    let a = &photo.axes;
    let horizon = HORIZON_MARGIN_DEG.to_radians().sin();
    let mut grounds = Vec::new();
    let mut sigmas = Vec::new();
    for sy in steps {
        for sx in steps {
            let (r, u) = (sx * across, sy * along);
            let ray: [f64; 3] =
                std::array::from_fn(|i| a.boresight[i] + r * a.right[i] + u * a.up[i]);
            let norm = (ray[0] * ray[0] + (ray[1] * ray[1] + ray[2] * ray[2])).sqrt();
            let usable = ray[2] / norm >= horizon;
            let mut z = photo.arm_elevation_m;
            let mut ground = f64::NAN;
            let mut sigma = f32::NAN;
            for _ in 0..RAY_ITERATIONS {
                let reach = (photo.camera_amsl_m - z).max(1.0) / if usable { ray[2] } else { 1.0 };
                let (lon, lat) = frame.lonlat(photo.x + ray[1] * reach, photo.y + ray[0] * reach);
                let sample = heights.sample(lat, lon);
                (ground, sigma) = (sample.height, sample.sigma);
                if !ground.is_nan() {
                    z = ground;
                }
            }
            if usable && !ground.is_nan() {
                grounds.push(ground);
                sigmas.push(sigma);
            }
        }
    }
    let (mean, sigma_terrain) = if grounds.is_empty() {
        (
            photo.arm_elevation_m,
            UNKNOWN_RELIEF_RATIO * (photo.camera_amsl_m - photo.arm_elevation_m),
        )
    } else {
        (
            pairwise_sum(&grounds, 0.0) / grounds.len() as f64,
            // NumPy divides the float32 sum by an intp count in float64, then rounds to float32.
            f64::from((f64::from(pairwise_sum(&sigmas, 0.0f32)) / grounds.len() as f64) as f32),
        )
    };
    FootprintGround {
        mean_m: mean,
        sigma_h_m: py_hypot(&[photo.sigma_arm_m, sigma_terrain]),
        arm_m: photo.arm_elevation_m,
        known: !grounds.is_empty(),
    }
}

/// NumPy's pairwise sum, which its `mean` runs in the array's own precision.
fn pairwise_sum<T: Copy + std::ops::Add<Output = T>>(values: &[T], zero: T) -> T {
    const BLOCK: usize = 128;
    let n = values.len();
    if n < 8 {
        values.iter().fold(zero, |acc, &v| acc + v)
    } else if n <= BLOCK {
        let mut r: [T; 8] = std::array::from_fn(|k| values[k]);
        let mut i = 8;
        while i < n - n % 8 {
            for (k, slot) in r.iter_mut().enumerate() {
                *slot = *slot + values[i + k];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        for &v in &values[i..] {
            res = res + v;
        }
        res
    } else {
        let mut half = n / 2;
        half -= half % 8;
        pairwise_sum(&values[..half], zero) + pairwise_sum(&values[half..], zero)
    }
}

/// The posed shutters with camera axes. The camera altitude is this sortie's arm reference plus
/// the relative altitude.
pub fn ground_photos(
    material: &SortieMaterial,
    sortie: usize,
    pointing: CameraPointing,
    frame: &LocalMetricFrame,
    arm: &ArmReference,
    sigma_att_deg: f64,
) -> Vec<GroundPhoto> {
    material
        .shutters()
        .iter()
        .filter_map(|shutter| {
            let pose = shutter.pose?;
            let axes = camera_axes(&pose.camera(), pointing)?;
            let [x, y] = frame.xy(pose.lat, pose.lon);
            Some(GroundPhoto {
                sortie,
                number: shutter.number,
                x,
                y,
                camera_amsl_m: arm.elevation_m + pose.alt_rel_m,
                arm_elevation_m: arm.elevation_m,
                axes,
                h_acc_m: shutter.gnss.and_then(|g| g.h_acc_m).unwrap_or(0.0),
                sigma_att_deg,
                sigma_arm_m: arm.sigma_m,
                usable: true,
            })
        })
        .collect()
}

/// Cameras are in sortie order and a photo projects through its own sortie's camera. A camera
/// with no pixel count gives no GSD. With `yaw_unknown` the photo may have turned any way at its
/// tilt: the upper bound is every heading and there is no lower bound.
///
/// The grid pads the extent's box by half a photo diagonal so an edge photo keeps all the cells it
/// saw; a cut mask would skew the overlap share.
pub fn project_on_ground(
    photos: &[GroundPhoto],
    cameras: &[CaptureCamera],
    frame: &LocalMetricFrame,
    extent: &Region,
    heights: &GroundHeights,
    yaw_unknown: bool,
) -> GroundCells {
    let boxes: Vec<(&GroundPhoto, Option<[f64; 4]>)> = photos
        .iter()
        .map(|p| {
            (
                p,
                view_box(p, &cameras[p.sortie], heights, frame, yaw_unknown),
            )
        })
        .collect();
    let angle = principal_angle(extent);
    let mut visit_m2 = 0.0;
    for b in boxes.iter().filter_map(|(_, b)| *b) {
        visit_m2 += window_m2(angle, &corners(b));
    }
    // Ground below the arm widens the photos and would cut the outer lines' masks: pad by the
    // height above the lowest ground in the extent.
    let lowest = extent
        .bounds()
        .and_then(|b| lowest_ground(heights, frame, b));
    let mut margin: f64 = 0.0;
    for camera in distinct(photos.iter().map(|p| cameras[p.sortie])) {
        let height = median(
            photos
                .iter()
                .filter(|p| cameras[p.sortie] == camera)
                .map(|p| p.camera_amsl_m - lowest.unwrap_or(p.arm_elevation_m))
                .collect(),
        )
        .unwrap_or(0.0);
        margin = margin.max(
            height.max(0.0) * py_hypot(&[tan_half(camera.hfov_deg), tan_half(camera.vfov_deg)]),
        );
    }
    let grid = grid_along(extent, visit_m2, margin);
    let inside = grid.mask(extent);
    let cells = grid.cell_total();
    let (mut ground_m, mut sigma_m, mut filled) = (
        Vec::with_capacity(cells),
        Vec::with_capacity(cells),
        Vec::with_capacity(cells),
    );
    for row in 0..grid.ny {
        for col in 0..grid.nx {
            let [x, y] = grid.centre(row as f64, col as f64);
            let (lon, lat) = frame.lonlat(x, y);
            let sample = heights.sample(lat, lon);
            ground_m.push(sample.height as f32);
            sigma_m.push(sample.sigma);
            filled.push(sample.filled);
        }
    }
    let terrain_known: Vec<bool> = (0..cells)
        .map(|k| inside[k] && !ground_m[k].is_nan())
        .collect();
    let terrain_filled: Vec<bool> = (0..cells).map(|k| inside[k] && filled[k]).collect();

    let mut counts = CellCounts {
        upper: vec![0; cells],
        nominal: vec![0; cells],
        lower: vec![0; cells],
        any_upper: vec![0; cells],
    };
    let mut gsd_m = [
        vec![f32::INFINITY; cells],
        vec![f32::INFINITY; cells],
        vec![f32::INFINITY; cells],
    ];
    let mut sights = Vec::new();
    let mut cell_visits = 0;
    for (photo, view) in &boxes {
        let Some(view) = view else {
            continue;
        };
        let Some(window) = grid.window_of(corners(*view)) else {
            continue;
        };
        cell_visits += window.len();
        let camera = &cameras[photo.sortie];
        let sight = sight(
            photo,
            camera,
            &grid,
            &window,
            &ground_m,
            &sigma_m,
            camera.ifov(),
            yaw_unknown,
        );
        for (k, cell) in window_cells(&grid, &window).enumerate() {
            counts.any_upper[cell] = counts.any_upper[cell].wrapping_add(u16::from(sight.upper[k]));
            if !photo.usable {
                continue;
            }
            counts.upper[cell] = counts.upper[cell].wrapping_add(u16::from(sight.upper[k]));
            counts.nominal[cell] = counts.nominal[cell].wrapping_add(u16::from(sight.nominal[k]));
            counts.lower[cell] = counts.lower[cell].wrapping_add(u16::from(sight.lower[k]));
            if let Some(gsd) = &sight.gsd {
                let seen = [sight.upper[k], sight.nominal[k], sight.lower[k]];
                for (layer, (&on, values)) in gsd_m.iter_mut().zip(seen.iter().zip(gsd)) {
                    if on {
                        layer[cell] = layer[cell].min(values[k] as f32);
                    }
                }
            }
        }
        sights.push(PhotoSight {
            sortie: photo.sortie,
            number: photo.number,
            usable: photo.usable,
            window,
            seen: sight.nominal,
        });
    }
    let gsd_cm = cameras.iter().any(|c| c.ifov().is_some()).then(|| {
        let [best, nominal, worst] = gsd_m.map(|layer| {
            layer
                .into_iter()
                .map(|m| if m.is_infinite() { f32::NAN } else { m * 100.0 })
                .collect()
        });
        CellGsd {
            best,
            nominal,
            worst,
        }
    });
    GroundCells {
        grid,
        inside,
        ground_m,
        sigma_m,
        terrain_known,
        terrain_filled,
        counts,
        gsd_cm,
        sights,
        cell_visits,
    }
}

/// The spread (p95 - p5) of the ground heights inside the extent over the planned height above
/// ground. It tells rugged sites.
pub fn site_relief_ratio(cells: &GroundCells, plan_agl_m: f64) -> Option<f64> {
    let mut heights: Vec<f32> = cells
        .ground_m
        .iter()
        .zip(&cells.terrain_known)
        .filter_map(|(&h, &known)| known.then_some(h))
        .collect();
    if heights.is_empty() || plan_agl_m <= 0.0 {
        return None;
    }
    heights.sort_by(f32::total_cmp);
    Some((percentile(&heights, 95.0) - percentile(&heights, 5.0)) / plan_agl_m)
}

/// NumPy's `percentile` (method `linear`) of sorted `float32` values: the neighbours' difference
/// stays `float32`, the interpolation is `float64`.
fn percentile(sorted: &[f32], q: f64) -> f64 {
    let n = sorted.len();
    let virtual_index = (n - 1) as f64 * (q / 100.0);
    let previous = (virtual_index.floor() as usize).min(n - 1);
    let next = (previous + 1).min(n - 1);
    let gamma = virtual_index - previous as f64;
    let (a, b) = (sorted[previous], sorted[next]);
    let diff = f64::from(b - a);
    if gamma >= 0.5 {
        f64::from(b) - diff * (1.0 - gamma)
    } else {
        f64::from(a) + diff * gamma
    }
}

struct Sight {
    upper: Vec<bool>,
    nominal: Vec<bool>,
    lower: Vec<bool>,
    /// Lower, nominal and upper GSD (m) per window cell.
    gsd: Option<[Vec<f64>; 3]>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "one photo against the grid's layers"
)]
fn sight(
    photo: &GroundPhoto,
    camera: &CaptureCamera,
    grid: &PrincipalAxisGrid,
    window: &Window,
    ground_m: &[f32],
    sigma_m: &[f32],
    ifov: Option<f64>,
    yaw_unknown: bool,
) -> Sight {
    let height_home = photo.camera_amsl_m - photo.arm_elevation_m;
    let (half_h, half_v) = (
        camera.hfov_deg.to_radians() / 2.0,
        camera.vfov_deg.to_radians() / 2.0,
    );
    let a = &photo.axes;
    let tilt = a.boresight[2].clamp(-1.0, 1.0).acos();
    let diagonal = py_hypot(&[half_h.tan(), half_v.tan()]).atan();
    let (arm, relief, sigma_arm, camera_z) = (
        photo.arm_elevation_m as f32,
        (UNKNOWN_RELIEF_RATIO * height_home) as f32,
        photo.sigma_arm_m as f32,
        photo.camera_amsl_m as f32,
    );
    let att = photo.sigma_att_deg.to_radians();
    let n = window.len();
    let mut out = Sight {
        upper: vec![false; n],
        nominal: vec![false; n],
        lower: vec![!yaw_unknown; n],
        gsd: ifov.map(|_| [vec![0.0; n], vec![0.0; n], vec![0.0; n]]),
    };
    let centres = grid.centres(window);
    for (k, cell) in window_cells(grid, window).enumerate() {
        let [x, y] = centres[k];
        let unknown = ground_m[cell].is_nan();
        let z = if unknown { arm } else { ground_m[cell] };
        let sigma_terrain = if unknown { relief } else { sigma_m[cell] };
        let sigma_h = sigma_arm.hypot(sigma_terrain);
        let (north, east) = (y - photo.y, x - photo.x);
        let mut gsds = [0.0; 3];
        for (s, shift) in [-1.0f32, 0.0, 1.0].into_iter().enumerate() {
            let down32 = camera_z - (z + shift * sigma_h);
            let down = f64::from(down32);
            let b = north * a.boresight[0] + east * a.boresight[1] + down * a.boresight[2];
            let r = north * a.right[0] + east * a.right[1] + down * a.right[2];
            let u = north * a.up[0] + east * a.up[1] + down * a.up[2];
            let ahead = b > 0.0;
            let across = r.abs().atan2(b);
            let along = u.abs().atan2(b);
            let distance = (north * north + east * east + f64::from(down32 * down32)).sqrt();
            let margin = att + photo.h_acc_m.atan2(distance);
            if yaw_unknown {
                // Every heading at this tilt is possible: the cell shows at some yaw when its angle
                // from straight down is within half the diagonal view of the tilt.
                let off_down = (down / distance.max(1e-6)).clamp(-1.0, 1.0).acos();
                out.upper[k] |= down > 0.0 && (off_down - tilt).abs() <= diagonal + margin;
            } else {
                out.upper[k] |= ahead && across <= half_h + margin && along <= half_v + margin;
                out.lower[k] &= ahead && across <= half_h - margin && along <= half_v - margin;
            }
            if shift == 0.0 {
                out.nominal[k] = ahead && across <= half_h && along <= half_v;
            }
            if let Some(ifov) = ifov {
                // Slant distance x pixel angle / cos(angle from vertical), on a level patch.
                gsds[s] = if down32 > 0.0 {
                    distance * distance * ifov / f64::from(down32.max(1e-6))
                } else {
                    f64::INFINITY
                };
            }
        }
        if let Some(gsd) = &mut out.gsd {
            gsd[0][k] = gsds[0].min(gsds[1]).min(gsds[2]);
            gsd[1][k] = gsds[1];
            gsd[2][k] = gsds[0].max(gsds[1]).max(gsds[2]);
        }
    }
    out
}

/// Global row-major cell indexes of a window, in window order.
fn window_cells<'a>(
    grid: &'a PrincipalAxisGrid,
    window: &'a Window,
) -> impl Iterator<Item = usize> + 'a {
    window
        .rows
        .clone()
        .flat_map(move |row| window.cols.clone().map(move |col| row * grid.nx + col))
}

/// The frame-metre box a photo can see: corner rays on the lowest and highest local terrain. `None`
/// when a ray runs near the horizon.
fn view_box(
    photo: &GroundPhoto,
    camera: &CaptureCamera,
    heights: &GroundHeights,
    frame: &LocalMetricFrame,
    yaw_unknown: bool,
) -> Option<[f64; 4]> {
    let height_home = photo.camera_amsl_m - photo.arm_elevation_m;
    let margin = photo.sigma_att_deg.to_radians() + photo.h_acc_m.atan2(height_home.max(1.0));
    let relief = UNKNOWN_RELIEF_RATIO * height_home;
    let mut planes = (
        photo.arm_elevation_m - relief - photo.sigma_arm_m,
        photo.arm_elevation_m + relief + photo.sigma_arm_m,
    );
    for _ in 0..2 {
        let found = corners_box(photo, camera, planes, margin, yaw_unknown)?;
        planes = z_range(heights, frame, found, photo, relief);
    }
    corners_box(photo, camera, planes, margin, yaw_unknown)
}

fn corners(b: [f64; 4]) -> [Xy; 4] {
    [[b[0], b[1]], [b[2], b[1]], [b[2], b[3]], [b[0], b[3]]]
}

fn corners_box(
    photo: &GroundPhoto,
    camera: &CaptureCamera,
    planes: (f64, f64),
    margin: f64,
    yaw_unknown: bool,
) -> Option<[f64; 4]> {
    if yaw_unknown {
        return circle_box(photo, camera, planes, margin);
    }
    let limit = 89.0f64.to_radians();
    let across = (camera.hfov_deg.to_radians() / 2.0 + margin)
        .min(limit)
        .tan();
    let along = (camera.vfov_deg.to_radians() / 2.0 + margin)
        .min(limit)
        .tan();
    let a = &photo.axes;
    let (mut xs, mut ys) = (vec![photo.x], vec![photo.y]);
    for (right, up) in [(-1.0, 1.0), (1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
        let (r, u) = (right * across, up * along);
        let ray: [f64; 3] = std::array::from_fn(|i| a.boresight[i] + r * a.right[i] + u * a.up[i]);
        let norm = (ray[0] * ray[0] + ray[1] * ray[1] + ray[2] * ray[2]).sqrt();
        if ray[2] / norm < HORIZON_MARGIN_DEG.to_radians().sin() {
            return None;
        }
        for plane in [planes.0, planes.1] {
            let reach = (photo.camera_amsl_m - plane).max(0.0) / ray[2];
            xs.push(photo.x + ray[1] * reach);
            ys.push(photo.y + ray[0] * reach);
        }
    }
    let min = |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min);
    let max = |v: &[f64]| v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    Some([min(&xs), min(&ys), max(&xs), max(&ys)])
}

/// Where a photo of unknown yaw can see: a square around the point under the camera.
fn circle_box(
    photo: &GroundPhoto,
    camera: &CaptureCamera,
    planes: (f64, f64),
    margin: f64,
) -> Option<[f64; 4]> {
    let tilt = photo.axes.boresight[2].clamp(-1.0, 1.0).acos();
    let diagonal = py_hypot(&[tan_half(camera.hfov_deg), tan_half(camera.vfov_deg)]).atan();
    let angle = tilt + diagonal + margin;
    if angle > (90.0 - HORIZON_MARGIN_DEG).to_radians() {
        return None;
    }
    let reach = (photo.camera_amsl_m - planes.0.min(planes.1)).max(0.0) * angle.tan();
    Some([
        photo.x - reach,
        photo.y - reach,
        photo.x + reach,
        photo.y + reach,
    ])
}

/// The lowest terrain height in a frame-metre box. `None` without a known sample.
fn lowest_ground(heights: &GroundHeights, frame: &LocalMetricFrame, b: [f64; 4]) -> Option<f64> {
    let window = heights.window(|x, y| frame.lonlat(x, y), b);
    window
        .heights
        .into_iter()
        .filter(|h| !h.is_nan())
        .reduce(f32::min)
        .map(f64::from)
}

/// (lowest - sigma, highest + sigma) of the terrain in the box. Unknown samples, or a box past the
/// raster, add the arm plane ± the relief guess.
fn z_range(
    heights: &GroundHeights,
    frame: &LocalMetricFrame,
    b: [f64; 4],
    photo: &GroundPhoto,
    relief: f64,
) -> (f64, f64) {
    let window = heights.window(|x, y| frame.lonlat(x, y), b);
    let (mut low, mut high) = (Vec::new(), Vec::new());
    let known: Vec<(f32, f32)> = window
        .heights
        .iter()
        .zip(&window.sigma)
        .filter(|(h, _)| !h.is_nan())
        .map(|(&h, &s)| (h - s, h + s))
        .collect();
    if !known.is_empty() {
        low.push(f64::from(
            known
                .iter()
                .map(|k| k.0)
                .filter(|v| !v.is_nan())
                .fold(f32::INFINITY, f32::min),
        ));
        high.push(f64::from(
            known
                .iter()
                .map(|k| k.1)
                .filter(|v| !v.is_nan())
                .fold(f32::NEG_INFINITY, f32::max),
        ));
    }
    if window.heights.is_empty() || known.len() < window.heights.len() || !window.covered {
        low.push(photo.arm_elevation_m - relief);
        high.push(photo.arm_elevation_m + relief);
    }
    let min = low.iter().copied().fold(f64::INFINITY, f64::min);
    let max = high.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    (min - photo.sigma_arm_m, max + photo.sigma_arm_m)
}

/// Per camera the median photo height times the half-view tangent; the largest of them.
fn half_width(photos: &[GroundPhoto], cameras: &[CaptureCamera]) -> f64 {
    distinct(photos.iter().map(|p| cameras[p.sortie]))
        .into_iter()
        .map(|camera| {
            let heights = photos
                .iter()
                .filter(|p| cameras[p.sortie] == camera)
                .map(|p| p.camera_amsl_m - p.arm_elevation_m)
                .collect();
            median(heights).unwrap_or(0.0) * tan_half(camera.hfov_deg)
        })
        .reduce(f64::max)
        .unwrap_or(0.0)
}

/// The distinct cameras in first-seen order.
fn distinct(cameras: impl Iterator<Item = CaptureCamera>) -> Vec<CaptureCamera> {
    let mut out: Vec<CaptureCamera> = Vec::new();
    for camera in cameras {
        if !out.contains(&camera) {
            out.push(camera);
        }
    }
    out
}
