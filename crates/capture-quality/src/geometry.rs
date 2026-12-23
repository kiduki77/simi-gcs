//! The `Geometry` stage: the site cut into cells on the ground model, and which photos see each
//! cell centre from their recorded pose. A photo sees a centre when the centre projects inside its
//! image, no coarser than the GSD bound and no flatter than the incidence bound. Nothing on the
//! ground hides anything.

use record_api::capture::{CalibrationFile, CaptureRecord, CaptureSet, GimbalFrame};
use simi_geo::drone::{
    CameraPose, Distortion, Geodetic, GimbalFrame as GeoGimbalFrame, GimbalState, Intrinsics,
    LocalNed, Mounting, Platform, UnitQuat, VehicleState, camera_pose,
};
use simi_geo::{LonLat, Utmk, ValidPolygon, from_utmk, to_utmk};

use crate::ground::GroundModel;
use crate::map::{GridSpec, SkipReason, SkippedImage};
use crate::tables::Weights;

pub(crate) type Vec3 = [f64; 3];

/// The NED direction straight up.
const UP: Vec3 = [0.0, 0.0, -1.0];

/// A photo the stage can place: where its camera was, in the site frame, and where it looked.
pub(crate) struct Photo {
    pub name: String,
    pub pose: CameraPose,
    pub intr: Intrinsics,
    pub at: Utmk,
    pub ned: Vec3,
    /// Present for a photo left out for low confidence: it is placed only to say what it would
    /// have seen.
    pub weak: Option<Weakness>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Weakness {
    Image,
    Pose,
}

/// Every photo the records can place, in name order, and the records that cannot be counted.
pub(crate) fn photos(
    set: &CaptureSet,
    frame: &LocalNed,
    weights: &Weights,
) -> (Vec<Photo>, Vec<SkippedImage>) {
    let mut records: Vec<&CaptureRecord> = set.records.iter().collect();
    records.sort_by(|a, b| {
        (&a.image.name, a.seq, &a.image.sha256).cmp(&(&b.image.name, b.seq, &b.image.sha256))
    });
    let mut photos = Vec::new();
    let mut skipped = Vec::new();
    for record in records {
        let weak = (record.confidence.overall < weights.photos.min_overall).then(|| {
            let c = &record.confidence;
            if c.image < c.pose.min(c.time) {
                Weakness::Image
            } else {
                Weakness::Pose
            }
        });
        match place(record, &set.calibrations) {
            Ok((pose, intr, geodetic)) => {
                if weak.is_some() {
                    skipped.push(SkippedImage {
                        name: record.image.name.clone(),
                        reason: SkipReason::LowConfidence,
                    });
                }
                photos.push(Photo {
                    name: record.image.name.clone(),
                    pose,
                    intr,
                    at: to_utmk(LonLat {
                        lon: geodetic.lon_deg(),
                        lat: geodetic.lat_deg(),
                    }),
                    ned: frame.to_ned(geodetic),
                    weak,
                });
            }
            Err(reason) => skipped.push(SkippedImage {
                name: record.image.name.clone(),
                reason: if weak.is_some() {
                    SkipReason::LowConfidence
                } else {
                    reason
                },
            }),
        }
    }
    (photos, skipped)
}

fn place(
    record: &CaptureRecord,
    calibrations: &[CalibrationFile],
) -> Result<(CameraPose, Intrinsics, Geodetic), SkipReason> {
    let p = record.position.as_ref().ok_or(SkipReason::NoPosition)?;
    let position =
        Geodetic::new(p.lat_deg, p.lon_deg, p.h_ellipsoid_m).map_err(|_| SkipReason::NoPosition)?;
    let attitude = record.attitude.as_ref().ok_or(SkipReason::NoAttitude)?;
    let vehicle_q = UnitQuat::new(attitude.vehicle_q).map_err(|_| SkipReason::NoAttitude)?;
    let gimbal = attitude.gimbal.as_ref().ok_or(SkipReason::NoGimbal)?;
    let gimbal_q = UnitQuat::new(gimbal.q).map_err(|_| SkipReason::NoGimbal)?;
    let camera = record.camera.as_ref().ok_or(SkipReason::NoCalibration)?;
    let calibration = calibrations
        .iter()
        .find(|c| c.name == camera.calibration)
        .ok_or(SkipReason::NoCalibration)?;
    let intr = Intrinsics::new(
        calibration.image_width_px,
        calibration.image_height_px,
        calibration.fx_px,
        calibration.fy_px,
        calibration.cx_px,
        calibration.cy_px,
        Distortion {
            k1: calibration.k[0],
            k2: calibration.k[1],
            p1: calibration.p[0],
            p2: calibration.p[1],
        },
    )
    .map_err(|_| SkipReason::NoCalibration)?;
    let pose = camera_pose(&Platform {
        vehicle: VehicleState {
            position,
            q_body_to_ned: vehicle_q,
        },
        gimbal: GimbalState {
            q: gimbal_q,
            frame: match gimbal.frame {
                GimbalFrame::Body => GeoGimbalFrame::Body,
                GimbalFrame::Earth => GeoGimbalFrame::Earth,
                GimbalFrame::Mixed => GeoGimbalFrame::Mixed,
            },
        },
        mounting: Mounting::default(),
    })
    .map_err(|_| SkipReason::NoPosition)?;
    Ok((pose, intr, position))
}

pub(crate) struct Cell {
    pub col: u32,
    pub row: u32,
    pub at: LonLat,
    pub plane: Utmk,
    /// The centre on the ground, when the ground model knows it.
    pub ground: Option<Geodetic>,
    pub ned: Vec3,
    pub normal: Vec3,
}

/// The cells whose centre lies in the site, row-major from the south-west.
pub(crate) struct Grid {
    pub spec: GridSpec,
    pub cells: Vec<Cell>,
    /// Per grid slot, the cell index when the slot's centre lies in the site.
    slots: Vec<Option<usize>>,
}

impl Grid {
    pub fn over(
        site: &ValidPolygon,
        ground: &dyn GroundModel,
        frame: &LocalNed,
        weights: &Weights,
    ) -> Grid {
        let (min, max) = plane_bounds(site.plane());
        let cell_m = cell_m(site, weights);
        let cols = ((max.x - min.x) / cell_m).ceil().max(1.0) as u32;
        let rows = ((max.y - min.y) / cell_m).ceil().max(1.0) as u32;
        let spec = GridSpec {
            origin_x: min.x,
            origin_y: min.y,
            cell_m,
            cols,
            rows,
        };
        let mut cells = Vec::new();
        let mut slots = vec![None; (cols * rows) as usize];
        for row in 0..rows {
            for col in 0..cols {
                let plane = Utmk {
                    x: min.x + (f64::from(col) + 0.5) * cell_m,
                    y: min.y + (f64::from(row) + 0.5) * cell_m,
                };
                if !site.covers(plane) {
                    continue;
                }
                let at = from_utmk(plane);
                let height = ground.height_ellipsoid_m(at);
                let geodetic = height.and_then(|h| Geodetic::new(at.lat, at.lon, h).ok());
                slots[(row * cols + col) as usize] = Some(cells.len());
                cells.push(Cell {
                    col,
                    row,
                    at,
                    plane,
                    ned: geodetic.map_or([0.0; 3], |g| frame.to_ned(g)),
                    normal: geodetic.map_or(UP, |_| normal(ground, plane, cell_m / 2.0)),
                    ground: geodetic,
                });
            }
        }
        Grid { spec, cells, slots }
    }

    /// The slot holding `p`, inside the grid or not.
    pub fn slot(&self, p: Utmk) -> Option<(u32, u32)> {
        let s = &self.spec;
        let col = ((p.x - s.origin_x) / s.cell_m).floor();
        let row = ((p.y - s.origin_y) / s.cell_m).floor();
        let inside =
            (0.0..f64::from(s.cols)).contains(&col) && (0.0..f64::from(s.rows)).contains(&row);
        inside.then_some((col as u32, row as u32))
    }

    /// The cell holding `p`.
    pub fn cell_at(&self, p: Utmk) -> Option<usize> {
        let (col, row) = self.slot(p)?;
        self.slots[(row * self.spec.cols + col) as usize]
    }

    /// The cells whose slot lies within `radius_m` of `p` along each axis.
    pub fn cells_near(&self, p: Utmk, radius_m: f64) -> impl Iterator<Item = usize> + '_ {
        let s = self.spec;
        let span = |v: f64, origin: f64, count: u32| {
            let lo = ((v - radius_m - origin) / s.cell_m).floor().max(0.0);
            let hi = (((v + radius_m - origin) / s.cell_m).floor() + 1.0).min(f64::from(count));
            if hi <= lo { 0..0 } else { lo as u32..hi as u32 }
        };
        let cols = span(p.x, s.origin_x, s.cols);
        let rows = span(p.y, s.origin_y, s.rows);
        rows.flat_map(move |row| cols.clone().map(move |col| (col, row)))
            .filter_map(move |(col, row)| self.slots[(row * s.cols + col) as usize])
    }
}

/// The side of the map's square cells for `site`: its longest side over `cells_across`, at least
/// `min_cell_m`.
pub(crate) fn cell_m(site: &ValidPolygon, weights: &Weights) -> f64 {
    let (min, max) = plane_bounds(site.plane());
    let longest = (max.x - min.x).max(max.y - min.y);
    (longest / f64::from(weights.grid.cells_across.max(1))).max(weights.grid.min_cell_m)
}

pub(crate) fn plane_bounds(plane: &[Utmk]) -> (Utmk, Utmk) {
    plane.iter().fold((plane[0], plane[0]), |(lo, hi), p| {
        (
            Utmk {
                x: lo.x.min(p.x),
                y: lo.y.min(p.y),
            },
            Utmk {
                x: hi.x.max(p.x),
                y: hi.y.max(p.y),
            },
        )
    })
}

/// The ground normal at `p` from the heights `d` metres east, west, north and south; straight up
/// where any of them is unknown.
fn normal(ground: &dyn GroundModel, p: Utmk, d: f64) -> Vec3 {
    let h = |dx: f64, dy: f64| {
        ground.height_ellipsoid_m(from_utmk(Utmk {
            x: p.x + dx,
            y: p.y + dy,
        }))
    };
    match (h(d, 0.0), h(-d, 0.0), h(0.0, d), h(0.0, -d)) {
        (Some(e), Some(w), Some(n), Some(s)) => {
            let (de, dn) = ((e - w) / (2.0 * d), (n - s) / (2.0 * d));
            unit([-dn, -de, -1.0])
        }
        _ => UP,
    }
}

pub(crate) fn unit(v: Vec3) -> Vec3 {
    let n = norm(v);
    [v[0] / n, v[1] / n, v[2] / n]
}

pub(crate) fn norm(v: Vec3) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

pub(crate) fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn angle_deg(a: Vec3, b: Vec3) -> f64 {
    (a[0] * b[0] + a[1] * b[1] + a[2] * b[2])
        .clamp(-1.0, 1.0)
        .acos()
        .to_degrees()
}

/// One photo seeing one cell centre.
#[derive(Debug, Clone, Copy)]
pub(crate) struct View {
    pub photo: usize,
    /// From the centre to the camera, unit, site NED.
    pub dir: Vec3,
    pub gsd_m: f64,
    pub incidence_deg: f64,
}

pub(crate) struct Bounds {
    pub max_gsd_m: f64,
    pub max_incidence_deg: f64,
}

/// Per cell, the views of every photo that sees its centre, in photo order.
pub(crate) fn sightings(grid: &Grid, photos: &[Photo], bounds: &Bounds) -> Vec<Vec<View>> {
    let mut views = vec![Vec::new(); grid.cells.len()];
    for (index, photo) in photos.iter().enumerate() {
        let reach = bounds.max_gsd_m * photo.intr.fx();
        for c in grid.cells_near(photo.at, reach) {
            let cell = &grid.cells[c];
            if let Some(view) = view_of(index, photo, cell, bounds) {
                views[c].push(view);
            }
        }
    }
    views
}

pub(crate) fn view_of(index: usize, photo: &Photo, cell: &Cell, bounds: &Bounds) -> Option<View> {
    let ground = cell.ground?;
    let (u, v) = photo.pose.project(&photo.intr, ground)?;
    let (w, h) = (
        f64::from(photo.intr.width()),
        f64::from(photo.intr.height()),
    );
    if !((-0.5..w - 0.5).contains(&u) && (-0.5..h - 0.5).contains(&v)) {
        return None;
    }
    let d = sub(photo.ned, cell.ned);
    let range = norm(d);
    let gsd_m = range / photo.intr.fx();
    let dir = unit(d);
    let incidence_deg = angle_deg(dir, cell.normal);
    (gsd_m <= bounds.max_gsd_m && incidence_deg <= bounds.max_incidence_deg).then_some(View {
        photo: index,
        dir,
        gsd_m,
        incidence_deg,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ViewStats {
    pub views: u32,
    pub spread_deg: f64,
    pub stereo_pairs: u32,
    pub incidence_deg: Option<f64>,
    pub gsd_m: Option<f64>,
}

pub(crate) fn stats<'a>(views: impl Iterator<Item = &'a View>, window: (f64, f64)) -> ViewStats {
    let views: Vec<&View> = views.collect();
    let mut spread_deg: f64 = 0.0;
    let mut stereo_pairs = 0;
    for (i, a) in views.iter().enumerate() {
        for b in &views[i + 1..] {
            let angle = angle_deg(a.dir, b.dir);
            spread_deg = spread_deg.max(angle);
            if (window.0..=window.1).contains(&angle) {
                stereo_pairs += 1;
            }
        }
    }
    ViewStats {
        views: views.len() as u32,
        spread_deg,
        stereo_pairs,
        incidence_deg: views.iter().map(|v| v.incidence_deg).reduce(f64::min),
        gsd_m: views.iter().map(|v| v.gsd_m).reduce(f64::min),
    }
}
