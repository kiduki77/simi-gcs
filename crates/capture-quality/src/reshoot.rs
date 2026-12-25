//! Choosing what to reshoot. Cells under the target score are grouped into connected places, cut
//! into short pieces one target flies, and each place gets two candidates: a nadir view with four
//! obliques over its centre, and short parallel nadir strips along its long axis. A candidate stays
//! only when at least `min_new_views` of its photos see the place's centre, two of them form an
//! angle inside the stereo window, and its photos make up most of the place's shortfall. A greedy
//! pick then takes the candidate with the best score gain over cost until nothing more fits the
//! budget.
//!
//! Cost is counted the way G4-34 counts it (`ops-mission/src/reshoot/judge.rs`): a view is a
//! [`VIEW_LINE_M`] pass with a photo every [`TRIGGER_M`], a strip one photo every `spacing_m`, and
//! the path runs through every pass end in request order at [`PLANNING_SPEED_MPS`]. Heights are
//! held to the budget's range where G4-34 measures them, at every pass end: a view or a strip
//! flies its planned height above the highest ground under its pass, and is left out when the
//! lowest ground falls more than the range's ceiling below it. The altitude limit is G4-34's to
//! judge.

use std::collections::{HashMap, VecDeque};

use simi_geo::drone::{
    CameraPose, Distortion, Geodetic, GimbalFrame, GimbalState, Intrinsics, LocalNed, Mounting,
    Platform, UnitQuat, VehicleState, camera_pose,
};
use simi_geo::{LonLat, Utmk, ValidPolygon, from_utmk, to_utmk};
use world_api::manifest::WorldRef;
use world_api::reshoot::{
    CaptureSetId, GIMBAL_PITCH_DEG, GeoPoint, GeoPoint3, Look, MAX_STRIP_M, MAX_STRIPS,
    MAX_TARGETS, RequestSource, ReshootBasis, ReshootBudget, ReshootCamera, ReshootReason,
    ReshootRequest, ReshootRequestId, ReshootTarget, STRIP_SPACING_M, StripRequest, TargetId,
    ViewRequest,
};

use crate::geometry::{Vec3, angle_deg, cell_m, norm, plane_bounds, unit};
use crate::ground::GroundModel;
use crate::map::{CellQuality, QualityMap};
use crate::tables::Weights;

/// G4-34's view pass length, photo spacing and planning speed.
const VIEW_LINE_M: f64 = 4.0;
const TRIGGER_M: f64 = 2.0;
const PLANNING_SPEED_MPS: f64 = 5.0;
const VIEW_PHOTOS: u64 = 3;
const LOOK_HEADINGS_DEG: [f64; 4] = [0.0, 90.0, 180.0, 270.0];
/// The narrowest side of a target region. The request check holds a region to the polygon
/// clearance and area of `simi_geo`, and a cell of the smallest size is exactly that wide, so a
/// region of one row of such cells would pass or fail on rounding.
const MIN_REGION_SIDE_M: f64 = 2.0 * simi_geo::polygon::MIN_CLEARANCE_M;

/// What the request carries besides the targets. The caller chooses the id, so the same input
/// makes the same request.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestHeader {
    pub id: ReshootRequestId,
    pub world: Option<WorldRef>,
    pub capture: CaptureSetId,
    pub round: u16,
    pub created_at: i64,
    pub source: RequestSource,
    pub basis: ReshootBasis,
}

/// The ground [`assess`](crate::assess) and [`plan_reshoot`] read for `site`, as its south-west
/// and north-east corners: the site's box on the UTM-K plane grown by a grid cell and by the
/// farthest a reshoot candidate reaches past the place it serves. A place whose rectangle turns
/// off the grid can reach past this box; a candidate without ground is left out. `None` when the
/// camera is not one the planner can use.
pub fn ground_bounds(
    site: &ValidPolygon,
    basis: &ReshootBasis,
    budget: &ReshootBudget,
    weights: &Weights,
) -> Option<(LonLat, LonLat)> {
    let reach = Layout::of(basis, budget)?.reach_m(weights) + cell_m(site, weights);
    let (min, max) = plane_bounds(site.plane());
    let corners = [
        (min.x - reach, min.y - reach),
        (max.x + reach, min.y - reach),
        (max.x + reach, max.y + reach),
        (min.x - reach, max.y + reach),
    ]
    .map(|(x, y)| from_utmk(Utmk { x, y }));
    let fold = |pick: fn(&LonLat) -> f64, start: f64, f: fn(f64, f64) -> f64| {
        corners.iter().map(pick).fold(start, f)
    };
    Some((
        LonLat {
            lon: fold(|p| p.lon, f64::INFINITY, f64::min),
            lat: fold(|p| p.lat, f64::INFINITY, f64::min),
        },
        LonLat {
            lon: fold(|p| p.lon, f64::NEG_INFINITY, f64::max),
            lat: fold(|p| p.lat, f64::NEG_INFINITY, f64::max),
        },
    ))
}

/// The height, footprint and line spacing every candidate for the request's targets is made
/// with.
struct Layout {
    camera: PlanCamera,
    agl: f64,
    footprint: Footprint,
    line_spacing: f64,
}

impl Layout {
    fn of(basis: &ReshootBasis, budget: &ReshootBudget) -> Option<Layout> {
        let camera = PlanCamera::of(&basis.camera)?;
        let agl = (basis.targets.gsd_m_per_px * camera.intr.fx())
            .clamp(budget.alt_agl_m.0, budget.alt_agl_m.1);
        let footprint = Footprint {
            across: f64::from(camera.intr.width()) * agl / camera.intr.fx(),
            along: f64::from(camera.intr.height()) * agl / camera.intr.fy(),
        };
        Some(Layout {
            camera,
            agl,
            footprint,
            line_spacing: footprint.across * (1.0 - basis.targets.side_overlap),
        })
    }

    /// How far past a place's rectangle a candidate reads the ground: an oblique stands off its
    /// centre by `agl` over the tangent of the oblique pitch, and its pass runs half a view line
    /// on; a strip runs half a footprint past the place's ends, and its outer lines stay inside.
    fn reach_m(&self, weights: &Weights) -> f64 {
        let pitch = weights.plan.oblique_pitch_deg.to_radians().abs();
        let oblique = self.agl / pitch.tan() + VIEW_LINE_M / 2.0;
        oblique.max(self.footprint.along / 2.0)
    }
}

/// The request for the map's worst places that fits `budget`, or `None` when no place needs a
/// reshoot or none fits.
pub fn plan_reshoot(
    map: &QualityMap,
    ground: &dyn GroundModel,
    budget: &ReshootBudget,
    header: &RequestHeader,
    weights: &Weights,
) -> Option<ReshootRequest> {
    let Layout {
        camera,
        agl,
        footprint,
        line_spacing,
    } = Layout::of(&header.basis, budget)?;
    let basis = &header.basis.targets;
    let planner = Planner {
        map,
        ground,
        camera,
        agl,
        footprint,
        line_spacing,
        photo_spacing: round(
            (footprint.along * (1.0 - basis.front_overlap)).clamp(
                TRIGGER_M.max(*STRIP_SPACING_M.start()),
                *STRIP_SPACING_M.end(),
            ),
            3,
        ),
        max_agl: budget.alt_agl_m.1,
        weights,
    };
    let places = planner.places();
    let options: Vec<Vec<Candidate>> = places.iter().map(|p| planner.candidates(p)).collect();
    let picked = pick(&options, budget);
    if picked.is_empty() {
        return None;
    }
    let targets = picked
        .iter()
        .enumerate()
        .map(|(n, &(p, option))| {
            let place = &places[p];
            let candidate = &options[p][option];
            ReshootTarget {
                id: target_id(header.round, n + 1),
                region: place.region.clone(),
                centroid: place.centroid,
                reason: place.reason.clone(),
                confidence: round(place.confidence, 4),
                min_new_views: weights.plan.min_new_views,
                stereo_angle_deg: map.targets.stereo_angle_deg,
                views: candidate.views.clone(),
                strips: candidate.strips.clone(),
            }
        })
        .collect();
    Some(ReshootRequest {
        id: header.id,
        world: header.world.clone(),
        capture: header.capture.clone(),
        round: header.round,
        created_at: header.created_at,
        source: header.source.clone(),
        analysis: map.stages.clone(),
        budget: *budget,
        basis: header.basis.clone(),
        targets,
    })
}

fn target_id(round: u16, n: usize) -> TargetId {
    use serde::Deserialize;
    use serde::de::IntoDeserializer;
    let text = format!("r{round}-t{n:03}");
    TargetId::deserialize(IntoDeserializer::<serde::de::value::Error>::into_deserializer(text))
        .expect("a target id is a string")
}

/// `value` to `digits` decimals, so the JSON shows them and no float noise.
fn round(value: f64, digits: i32) -> f64 {
    let k = 10f64.powi(digits);
    (value * k).round() / k
}

fn geo_point(p: LonLat) -> GeoPoint {
    GeoPoint {
        lat: round(p.lat, 8),
        lon: round(p.lon, 8),
    }
}

fn geo_point3(p: LonLat, h: f64) -> GeoPoint3 {
    let g = geo_point(p);
    GeoPoint3 {
        lat: g.lat,
        lon: g.lon,
        h_ellipsoid_m: round(h, 3),
    }
}

fn plane(p: &GeoPoint3) -> Utmk {
    to_utmk(LonLat {
        lon: p.lon,
        lat: p.lat,
    })
}

fn distance(a: Utmk, b: Utmk) -> f64 {
    (b.x - a.x).hypot(b.y - a.y)
}

struct PlanCamera {
    intr: Intrinsics,
}

impl PlanCamera {
    fn of(camera: &ReshootCamera) -> Option<PlanCamera> {
        let (w, h) = (camera.image_width_px, camera.image_height_px);
        let fx = camera.focal_length_mm / camera.sensor_width_mm * f64::from(w);
        let fy = camera.focal_length_mm / camera.sensor_height_mm * f64::from(h);
        let intr = Intrinsics::new(
            w,
            h,
            fx,
            fy,
            (f64::from(w) - 1.0) / 2.0,
            (f64::from(h) - 1.0) / 2.0,
            Distortion::default(),
        )
        .ok()?;
        Some(PlanCamera { intr })
    }
}

#[derive(Debug, Clone, Copy)]
struct Footprint {
    across: f64,
    along: f64,
}

/// One connected run of low cells, cut to what one target can fly.
struct Place {
    cells: Vec<usize>,
    region: Vec<GeoPoint>,
    centroid: GeoPoint3,
    /// Along and across the long axis, on the UTM-K plane.
    axis: (Vec2, Vec2),
    centre: Vec2,
    u: (f64, f64),
    v: (f64, f64),
    deficit: Vec<f64>,
    reason: ReshootReason,
    confidence: f64,
}

type Vec2 = [f64; 2];

/// One way to reshoot a place.
struct Candidate {
    views: Vec<ViewRequest>,
    strips: Vec<StripRequest>,
    route: Vec<Utmk>,
    images: u64,
    length_m: f64,
    gain: f64,
}

struct Planner<'a> {
    map: &'a QualityMap,
    ground: &'a dyn GroundModel,
    camera: PlanCamera,
    agl: f64,
    footprint: Footprint,
    line_spacing: f64,
    photo_spacing: f64,
    max_agl: f64,
    weights: &'a Weights,
}

impl Planner<'_> {
    fn cell_xy(&self, cell: &CellQuality) -> Vec2 {
        let g = &self.map.grid;
        [
            g.origin_x + (f64::from(cell.col) + 0.5) * g.cell_m,
            g.origin_y + (f64::from(cell.row) + 0.5) * g.cell_m,
        ]
    }

    fn ground_at(&self, p: Vec2) -> Option<f64> {
        self.ground
            .height_ellipsoid_m(from_utmk(Utmk { x: p[0], y: p[1] }))
    }

    /// Low cells with known ground, in connected groups, each cut into pieces one target flies.
    fn places(&self) -> Vec<Place> {
        let cells = &self.map.cells;
        let low: Vec<bool> = cells
            .iter()
            .map(|c| c.ground_h_m.is_some() && c.score < self.weights.plan.target_below)
            .collect();
        let at: HashMap<(u32, u32), usize> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| ((c.col, c.row), i))
            .collect();
        let mut seen = vec![false; cells.len()];
        let mut places = Vec::new();
        for start in 0..cells.len() {
            if !low[start] || seen[start] {
                continue;
            }
            let mut group = Vec::new();
            let mut queue = VecDeque::from([start]);
            seen[start] = true;
            while let Some(i) = queue.pop_front() {
                group.push(i);
                let (col, row) = (cells[i].col, cells[i].row);
                let around = [
                    (col.wrapping_sub(1), row),
                    (col + 1, row),
                    (col, row.wrapping_sub(1)),
                    (col, row + 1),
                ];
                for key in around {
                    if let Some(&j) = at.get(&key)
                        && low[j]
                        && !seen[j]
                    {
                        seen[j] = true;
                        queue.push_back(j);
                    }
                }
            }
            group.sort_unstable();
            places.extend(
                self.cut(&group)
                    .into_iter()
                    .filter_map(|piece| self.place(piece)),
            );
        }
        places
    }

    fn axis(&self, group: &[usize]) -> (Vec2, Vec2) {
        let pts: Vec<Vec2> = group
            .iter()
            .map(|&i| self.cell_xy(&self.map.cells[i]))
            .collect();
        let n = pts.len() as f64;
        let mx = pts.iter().map(|p| p[0]).sum::<f64>() / n;
        let my = pts.iter().map(|p| p[1]).sum::<f64>() / n;
        let (mut sxx, mut syy, mut sxy) = (0.0, 0.0, 0.0);
        for p in &pts {
            let (dx, dy) = (p[0] - mx, p[1] - my);
            sxx += dx * dx;
            syy += dy * dy;
            sxy += dx * dy;
        }
        let (s, c) = (0.5 * (2.0 * sxy).atan2(sxx - syy)).sin_cos();
        ([c, s], [-s, c])
    }

    /// Pieces no longer than one strip and no wider than [`MAX_STRIPS`] lines.
    fn cut(&self, group: &[usize]) -> Vec<Vec<usize>> {
        let cell_m = self.map.grid.cell_m;
        let (u, v) = self.axis(group);
        let along = (MAX_STRIP_M - self.footprint.along - cell_m)
            .min(self.weights.plan.max_place_m)
            .max(cell_m);
        let across = (MAX_STRIPS as f64 * self.line_spacing - cell_m).max(cell_m);
        let coords: Vec<Vec2> = group
            .iter()
            .map(|&i| {
                let p = self.cell_xy(&self.map.cells[i]);
                [dot(p, u), dot(p, v)]
            })
            .collect();
        let u0 = coords.iter().map(|c| c[0]).fold(f64::INFINITY, f64::min);
        let v0 = coords.iter().map(|c| c[1]).fold(f64::INFINITY, f64::min);
        let mut pieces: Vec<((i64, i64), Vec<usize>)> = Vec::new();
        for (&i, c) in group.iter().zip(&coords) {
            let key = (
                ((c[0] - u0) / along).floor() as i64,
                ((c[1] - v0) / across).floor() as i64,
            );
            match pieces.iter_mut().find(|(k, _)| *k == key) {
                Some((_, cells)) => cells.push(i),
                None => pieces.push((key, vec![i])),
            }
        }
        pieces.into_iter().map(|(_, cells)| cells).collect()
    }

    fn place(&self, cells: Vec<usize>) -> Option<Place> {
        let half = self.map.grid.cell_m / 2.0;
        let (u, v) = self.axis(&cells);
        let (mut ur, mut vr) = (
            (f64::INFINITY, f64::NEG_INFINITY),
            (f64::INFINITY, f64::NEG_INFINITY),
        );
        for &i in &cells {
            let p = self.cell_xy(&self.map.cells[i]);
            let (a, b) = (dot(p, u), dot(p, v));
            ur = (ur.0.min(a - half), ur.1.max(a + half));
            vr = (vr.0.min(b - half), vr.1.max(b + half));
        }
        let widen = |(lo, hi): (f64, f64)| {
            let short = (MIN_REGION_SIDE_M - (hi - lo)).max(0.0) / 2.0;
            (lo - short, hi + short)
        };
        let (ur, vr) = (widen(ur), widen(vr));
        let to_xy = |a: f64, b: f64| [a * u[0] + b * v[0], a * u[1] + b * v[1]];
        let region = [(ur.0, vr.0), (ur.1, vr.0), (ur.1, vr.1), (ur.0, vr.1)]
            .map(|(a, b)| {
                let p = to_xy(a, b);
                geo_point(from_utmk(Utmk { x: p[0], y: p[1] }))
            })
            .to_vec();
        let centre = to_xy((ur.0 + ur.1) / 2.0, (vr.0 + vr.1) / 2.0);
        let h = self.ground_at(centre)?;
        let centroid = geo_point3(
            from_utmk(Utmk {
                x: centre[0],
                y: centre[1],
            }),
            h,
        );
        let deficit: Vec<f64> = cells
            .iter()
            .map(|&i| 1.0 - self.map.cells[i].score)
            .collect();
        let confidence = (deficit.iter().sum::<f64>() / deficit.len() as f64).clamp(0.0, 1.0);
        Some(Place {
            reason: self.reason(&cells, &deficit),
            cells,
            region,
            centroid,
            axis: (u, v),
            centre,
            u: ur,
            v: vr,
            deficit,
            confidence,
        })
    }

    /// The first reason the cells give, weighted by how far each falls short.
    /// FewViews counts with the fewest views any of the cells has.
    fn reason(&self, cells: &[usize], deficit: &[f64]) -> ReshootReason {
        let fewest = cells
            .iter()
            .map(|&i| self.map.cells[i].views)
            .min()
            .unwrap_or(0)
            .min(u32::from(u8::MAX)) as u8;
        let mut tally: Vec<(ReshootReason, f64)> = Vec::new();
        for (&i, d) in cells.iter().zip(deficit) {
            let reason = match self.map.cells[i].reasons.first() {
                Some(ReshootReason::FewViews { .. }) | None => {
                    ReshootReason::FewViews { have: fewest }
                }
                Some(r) => r.clone(),
            };
            match tally.iter_mut().find(|(r, _)| *r == reason) {
                Some((_, w)) => *w += d,
                None => tally.push((reason, *d)),
            }
        }
        tally
            .into_iter()
            .reduce(|best, next| if next.1 > best.1 { next } else { best })
            .map(|(r, _)| r)
            .unwrap_or(ReshootReason::Gap)
    }

    /// The candidates that make up most of the place's shortfall.
    fn candidates(&self, place: &Place) -> Vec<Candidate> {
        let needed = self.weights.plan.min_cover * place.deficit.iter().sum::<f64>();
        [self.local_grid(place), self.strips(place)]
            .into_iter()
            .flatten()
            .filter(|c| c.gain > 0.0 && c.gain >= needed)
            .collect()
    }

    /// The height of a view pass through `at` along `heading_deg`, the way a strip gets its own:
    /// `agl` over the highest ground under the pass, or `None` when the lowest ground then lies
    /// more than the budget's ceiling below it.
    fn view_height(&self, at: Vec2, heading_deg: f64) -> Option<f64> {
        let (s, co) = heading_deg.to_radians().sin_cos();
        let half = VIEW_LINE_M / 2.0;
        let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
        for d in [-half, 0.0, half] {
            let g = self.ground_at([at[0] + d * s, at[1] + d * co])?;
            (low, high) = (low.min(g), high.max(g));
        }
        let h = high + self.agl;
        (h - low <= self.max_agl + 1e-6).then_some(h)
    }

    /// A nadir view over the centre and four obliques looking at it from each side.
    fn local_grid(&self, place: &Place) -> Option<Candidate> {
        let c = place.centre;
        let ch = place.centroid.h_ellipsoid_m;
        let pitch = self.weights.plan.oblique_pitch_deg;
        let offset = self.agl / pitch.to_radians().abs().tan();
        let nadir = self.view_height(c, 0.0)?;
        let mut views = vec![ViewRequest {
            position: geo_point3(from_utmk(Utmk { x: c[0], y: c[1] }), nadir),
            look: Look {
                heading_deg: 0.0,
                pitch_deg: -90.0,
            },
            gsd_m_per_px: round((nadir - ch) / self.camera.intr.fx(), 6),
        }];
        for heading in LOOK_HEADINGS_DEG {
            let (s, co) = heading.to_radians().sin_cos();
            let at = [c[0] - offset * s, c[1] - offset * co];
            let h = self.view_height(at, heading)?;
            let drop = h - ch;
            let pitch = (-drop.atan2(offset).to_degrees())
                .clamp(*GIMBAL_PITCH_DEG.start(), *GIMBAL_PITCH_DEG.end());
            views.push(ViewRequest {
                position: geo_point3(from_utmk(Utmk { x: at[0], y: at[1] }), h),
                look: Look {
                    heading_deg: heading,
                    pitch_deg: round(pitch, 3),
                },
                gsd_m_per_px: round(offset.hypot(drop) / self.camera.intr.fx(), 6),
            });
        }
        let mut route = Vec::new();
        let shots: Vec<CameraPose> = views
            .iter()
            .map(|v| {
                let p = plane(&v.position);
                let (s, co) = v.look.heading_deg.to_radians().sin_cos();
                let half = VIEW_LINE_M / 2.0;
                route.push(Utmk {
                    x: p.x - half * s,
                    y: p.y - half * co,
                });
                route.push(Utmk {
                    x: p.x + half * s,
                    y: p.y + half * co,
                });
                self.shot(&v.position, v.look.heading_deg, v.look.pitch_deg)
            })
            .collect::<Option<_>>()?;
        self.candidate(place, views, Vec::new(), route, VIEW_PHOTOS * 5, &shots)
    }

    /// Parallel nadir strips along the place's long axis, reaching half a footprint past each end.
    fn strips(&self, place: &Place) -> Option<Candidate> {
        let (u, v) = place.axis;
        let width = place.v.1 - place.v.0;
        let lines = ((width / self.line_spacing).ceil() as usize).max(1);
        if lines > MAX_STRIPS {
            return None;
        }
        let reach = self.footprint.along / 2.0;
        let (a0, a1) = (place.u.0 - reach, place.u.1 + reach);
        let mid = (place.v.0 + place.v.1) / 2.0;
        let mut strips = Vec::new();
        let mut route = Vec::new();
        let mut shots = Vec::new();
        let mut images = 0;
        for line in 0..lines {
            let b = mid + (line as f64 - (lines as f64 - 1.0) / 2.0) * self.line_spacing;
            let ends = if line % 2 == 0 { [a0, a1] } else { [a1, a0] };
            let [start, end] = ends.map(|a| [a * u[0] + b * v[0], a * u[1] + b * v[1]]);
            let (gs, ge) = (self.ground_at(start)?, self.ground_at(end)?);
            let h = gs.max(ge) + self.agl;
            if h - gs.min(ge) > self.max_agl + 1e-6 {
                return None;
            }
            let [start, end] =
                [start, end].map(|p| geo_point3(from_utmk(Utmk { x: p[0], y: p[1] }), h));
            let (ps, pe) = (plane(&start), plane(&end));
            let length = distance(ps, pe);
            if !(length > 0.0 && length <= MAX_STRIP_M) {
                return None;
            }
            let heading = (pe.x - ps.x)
                .atan2(pe.y - ps.y)
                .to_degrees()
                .rem_euclid(360.0);
            let count = (length / self.photo_spacing).floor() as u64 + 1;
            for k in 0..count {
                let f = k as f64 * self.photo_spacing / length;
                let at = from_utmk(Utmk {
                    x: ps.x + f * (pe.x - ps.x),
                    y: ps.y + f * (pe.y - ps.y),
                });
                shots.push(self.shot(&geo_point3(at, h), heading, -90.0)?);
            }
            images += count;
            route.push(ps);
            route.push(pe);
            strips.push(StripRequest {
                start,
                end,
                gimbal_pitch_deg: -90.0,
                spacing_m: self.photo_spacing,
            });
        }
        self.candidate(place, Vec::new(), strips, route, images, &shots)
    }

    fn shot(&self, at: &GeoPoint3, heading_deg: f64, pitch_deg: f64) -> Option<CameraPose> {
        let position = Geodetic::new(at.lat, at.lon, at.h_ellipsoid_m).ok()?;
        camera_pose(&Platform {
            vehicle: VehicleState {
                position,
                q_body_to_ned: UnitQuat::IDENTITY,
            },
            gimbal: GimbalState {
                q: look(heading_deg, pitch_deg),
                frame: GimbalFrame::Earth,
            },
            mounting: Mounting::default(),
        })
        .ok()
    }

    /// The candidate, when its photos give the centre enough new views with a stereo pair.
    fn candidate(
        &self,
        place: &Place,
        views: Vec<ViewRequest>,
        strips: Vec<StripRequest>,
        route: Vec<Utmk>,
        images: u64,
        shots: &[CameraPose],
    ) -> Option<Candidate> {
        let min_new = u32::from(self.weights.plan.min_new_views);
        let c = &place.centroid;
        let centre = Geodetic::new(c.lat, c.lon, c.h_ellipsoid_m).ok()?;
        let seen = self.sightings(shots, centre);
        let (lo, hi) = self.map.targets.stereo_angle_deg;
        let stereo = seen.iter().enumerate().any(|(i, a)| {
            seen[i + 1..]
                .iter()
                .any(|b| (lo..=hi).contains(&angle_deg(*a, *b)))
        });
        if (seen.len() as u32) < min_new || !stereo {
            return None;
        }
        let gain = place
            .cells
            .iter()
            .zip(&place.deficit)
            .filter_map(|(&i, d)| {
                let cell = &self.map.cells[i];
                let h = cell.ground_h_m?;
                let at = Geodetic::new(cell.at.lat, cell.at.lon, h).ok()?;
                let new = self.sightings(shots, at).len() as f64;
                Some(d * (new / f64::from(min_new)).min(1.0))
            })
            .sum();
        let length_m = route.windows(2).map(|p| distance(p[0], p[1])).sum();
        Some(Candidate {
            views,
            strips,
            route,
            images,
            length_m,
            gain,
        })
    }

    /// From `point`, the unit direction to every shot that sees it inside the map's GSD and
    /// incidence bounds.
    fn sightings(&self, shots: &[CameraPose], point: Geodetic) -> Vec<Vec3> {
        let frame = LocalNed::new(point);
        let intr = &self.camera.intr;
        let (w, h) = (f64::from(intr.width()), f64::from(intr.height()));
        let max_gsd = self.map.targets.gsd_m_per_px * self.weights.geometry.max_gsd_ratio;
        let up = [0.0, 0.0, -1.0];
        shots
            .iter()
            .filter_map(|shot| {
                let (u, v) = shot.project(intr, point)?;
                if !((-0.5..w - 0.5).contains(&u) && (-0.5..h - 0.5).contains(&v)) {
                    return None;
                }
                let d = frame.to_ned(shot.frame.origin());
                let dir = unit(d);
                let ok = norm(d) / intr.fx() <= max_gsd
                    && angle_deg(dir, up) <= self.weights.geometry.max_incidence_deg;
                ok.then_some(dir)
            })
            .collect()
    }
}

fn dot(a: Vec2, b: Vec2) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}

/// The earth-frame gimbal looking along `heading_deg`, `pitch_deg` above the horizon.
fn look(heading_deg: f64, pitch_deg: f64) -> UnitQuat {
    let (sp, cp) = (heading_deg.to_radians() / 2.0).sin_cos();
    let (st, ct) = (pitch_deg.to_radians() / 2.0).sin_cos();
    UnitQuat::new([cp * ct, -sp * st, cp * st, sp * ct]).expect("a product of unit rotations")
}

/// Greedy by gain over cost: each round takes the candidate, one per place, with the best ratio
/// that still fits after the transit from the last pick.
fn pick(options: &[Vec<Candidate>], budget: &ReshootBudget) -> Vec<(usize, usize)> {
    let mut picked = Vec::new();
    let mut used = vec![false; options.len()];
    let (mut images, mut path) = (0u64, 0.0);
    let mut last: Option<Utmk> = None;
    while picked.len() < MAX_TARGETS {
        let mut best: Option<(f64, usize, usize, f64)> = None;
        for (p, candidates) in options.iter().enumerate() {
            if used[p] {
                continue;
            }
            for (o, c) in candidates.iter().enumerate() {
                let transit = last.map_or(0.0, |l| distance(l, c.route[0]));
                let leg = transit + c.length_m;
                let (total_images, total_path) = (images + c.images, path + leg);
                if total_images > u64::from(budget.max_images)
                    || total_path > budget.max_path_m
                    || total_path / PLANNING_SPEED_MPS > budget.max_time_s
                {
                    continue;
                }
                let cost = c.images as f64 / f64::from(budget.max_images)
                    + leg / budget.max_path_m
                    + leg / PLANNING_SPEED_MPS / budget.max_time_s;
                let ratio = c.gain / cost.max(f64::MIN_POSITIVE);
                if best.is_none_or(|(r, ..)| ratio > r) {
                    best = Some((ratio, p, o, leg));
                }
            }
        }
        let Some((_, p, o, leg)) = best else { break };
        let c = &options[p][o];
        used[p] = true;
        images += c.images;
        path += leg;
        last = c.route.last().copied();
        picked.push((p, o));
    }
    picked
}
