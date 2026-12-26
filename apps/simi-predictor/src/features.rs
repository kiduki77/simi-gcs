//! The head's inputs for regions of one chunk, ported from OpenFlyScan @ `c58f83e1` so they are
//! the features the head was trained on:
//! `surface_reprojection_check.check_surface_observations`,
//! `region_features.pack_current_region_inputs`, `view_supervision.pack_source_supported_inputs`
//! and `geometry_evidence.augment_current_inputs`. Only the region centres differ: they are the
//! requested cells, not proposals of upstream's own.

use crate::geometry::{Mat3, Vec3, covariance, eigh, median, median_point, quantile};
use crate::head::{QUERY_DIM, RGB_DIM, RegionFeatures, TOKEN_DIM, ViewFeatures};
use crate::photo::PATCH;

/// A camera of the chunk in the run's frame: `rotation` takes camera axes to the frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    pub rotation: Mat3,
    pub centre: Vec3,
}

impl Pose {
    fn local(&self, point: Vec3) -> Vec3 {
        self.rotation.transpose() * (point - self.centre)
    }
}

/// Pixel intrinsics at the run's size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Intrinsics {
    pub fx: f64,
    pub fy: f64,
    pub cx: f64,
    pub cy: f64,
}

impl Intrinsics {
    fn pixel(&self, camera: Vec3) -> [f64; 2] {
        [
            self.fx * camera.x / camera.z + self.cx,
            self.fy * camera.y / camera.z + self.cy,
        ]
    }
}

/// One chunk's Pi3X geometry at patch centres, placed in the run's frame, with the tokens the
/// head reads. Every per-patch array is `[view][row][column]`.
pub struct Cloud<'a> {
    pub views: usize,
    pub rows: usize,
    pub columns: usize,
    /// NaN where not finite.
    pub maps: Vec<Vec3>,
    /// Confidence logits.
    pub conf: Vec<f64>,
    pub poses: Vec<Pose>,
    pub intrinsics: Vec<Intrinsics>,
    /// `[.., 1024]` each.
    pub point: &'a [f32],
    pub confidence: &'a [f32],
    pub dino: &'a [f32],
    /// `[.., 6]`: RGB mean and deviation.
    pub rgb: &'a [f32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Behind,
    Outside,
    Invalid,
    Compared,
    DepthBoundary,
}

#[derive(Debug, Clone, Copy)]
struct Observation {
    view: usize,
    status: Status,
    uv_fraction: [f64; 2],
    expected_depth: f64,
    relative_depth_error: f64,
    depth_range: f64,
}

impl Observation {
    fn projectable(&self) -> bool {
        matches!(self.status, Status::Compared | Status::DepthBoundary)
    }
}

fn finite(p: &Vec3) -> bool {
    p.iter().all(|x| x.is_finite())
}

fn log1p(x: f64) -> f64 {
    x.ln_1p()
}

fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x.clamp(-60.0, 60.0)).exp())
}

fn sign(x: f64) -> f64 {
    if x > 0.0 {
        1.0
    } else if x < 0.0 {
        -1.0
    } else {
        0.0
    }
}

fn bilinear(dx: f64, dy: f64) -> [f64; 4] {
    [
        (1.0 - dx) * (1.0 - dy),
        dx * (1.0 - dy),
        (1.0 - dx) * dy,
        dx * dy,
    ]
}

impl Cloud<'_> {
    fn at(&self, view: usize, row: usize, column: usize) -> usize {
        (view * self.rows + row) * self.columns + column
    }

    fn patches(&self) -> usize {
        self.views * self.rows * self.columns
    }

    /// The four patches about a cell corner, in upstream's order.
    fn quad(&self, view: usize, row: usize, column: usize) -> [usize; 4] {
        [
            self.at(view, row, column),
            self.at(view, row, column + 1),
            self.at(view, row + 1, column),
            self.at(view, row + 1, column + 1),
        ]
    }

    fn token(&self, tokens: &[f32], patch: usize, dim: usize) -> Vec<f32> {
        tokens[patch * dim..(patch + 1) * dim].to_vec()
    }

    /// Each token array blended over `patches` with `weights`, in f32 as torch does.
    fn blend(&self, patches: &[usize], weights: &[f32]) -> [Vec<f32>; 4] {
        let mix = |tokens: &[f32], dim: usize| {
            let mut out = vec![0f32; dim];
            for (patch, weight) in patches.iter().zip(weights) {
                for (o, v) in out.iter_mut().zip(&tokens[patch * dim..(patch + 1) * dim]) {
                    *o += v * weight;
                }
            }
            out
        };
        [
            mix(self.point, TOKEN_DIM),
            mix(self.confidence, TOKEN_DIM),
            mix(self.dino, TOKEN_DIM),
            mix(self.rgb, RGB_DIM),
        ]
    }

    fn observe(&self, point: Vec3) -> Vec<Observation> {
        (0..self.views)
            .map(|view| {
                let none = |status| Observation {
                    view,
                    status,
                    uv_fraction: [0.0; 2],
                    expected_depth: 0.0,
                    relative_depth_error: 0.0,
                    depth_range: 0.0,
                };
                let pose = &self.poses[view];
                let local = pose.local(point);
                if local.z <= 1e-6 {
                    return none(Status::Behind);
                }
                let uv = self.intrinsics[view].pixel(local);
                let pixel = [uv[0] / PATCH as f64 - 0.5, uv[1] / PATCH as f64 - 0.5];
                let inside = (0.0..(self.columns - 1) as f64).contains(&pixel[0])
                    && (0.0..(self.rows - 1) as f64).contains(&pixel[1]);
                if !inside {
                    return none(Status::Outside);
                }
                let (x, y) = (pixel[0].floor() as usize, pixel[1].floor() as usize);
                let (dx, dy) = (pixel[0] - x as f64, pixel[1] - y as f64);
                let neighbours = self.quad(view, y, x).map(|i| self.maps[i]);
                if !neighbours.iter().all(finite) {
                    return none(Status::Invalid);
                }
                let z = neighbours.map(|n| pose.local(n).z);
                let (low, high) = z
                    .iter()
                    .fold((f64::INFINITY, f64::NEG_INFINITY), |(l, h), v| {
                        (l.min(*v), h.max(*v))
                    });
                let depth_range = (high - low) / local.z;
                let predicted: f64 = bilinear(dx, dy).iter().zip(z).map(|(w, z)| w * z).sum();
                Observation {
                    view,
                    status: if depth_range > 0.1 {
                        Status::DepthBoundary
                    } else {
                        Status::Compared
                    },
                    uv_fraction: [
                        uv[0] / (self.columns * PATCH) as f64,
                        uv[1] / (self.rows * PATCH) as f64,
                    ],
                    expected_depth: local.z,
                    relative_depth_error: (predicted - local.z) / local.z,
                    depth_range,
                }
            })
            .collect()
    }

    fn project(&self, point: Vec3, view: usize) -> Option<[f64; 2]> {
        let local = self.poses[view].local(point);
        if !finite(&local) || local.z <= 1e-6 {
            return None;
        }
        Some(self.intrinsics[view].pixel(local))
    }
}

/// What every region of a chunk shares: upstream's proposal origin, cell size and scale, the
/// points the moments come from, and the reliable points the source recovery reads.
pub struct Chunk<'a> {
    cloud: &'a Cloud<'a>,
    origin: Vec3,
    cell_size: f64,
    scale: f64,
    /// Patch indices with a finite point and confidence.
    valid: Vec<usize>,
    /// Patch indices with a finite point.
    finite: Vec<usize>,
    reliable: Vec<usize>,
    depths: Vec<f64>,
}

impl<'a> Chunk<'a> {
    /// `None` when the chunk has no finite point.
    pub fn new(cloud: &'a Cloud<'a>) -> Option<Chunk<'a>> {
        let finite_at: Vec<usize> = (0..cloud.patches())
            .filter(|i| finite(&cloud.maps[*i]))
            .collect();
        let valid: Vec<usize> = finite_at
            .iter()
            .copied()
            .filter(|i| cloud.conf[*i].is_finite())
            .collect();
        let points: Vec<Vec3> = valid.iter().map(|i| cloud.maps[*i]).collect();
        let origin = median_point(&points)?;
        let mut steps = Vec::new();
        for view in 0..cloud.views {
            for row in 0..cloud.rows {
                for column in 0..cloud.columns.saturating_sub(1) {
                    let a = cloud.maps[cloud.at(view, row, column)];
                    let b = cloud.maps[cloud.at(view, row, column + 1)];
                    let d = (b - a).norm();
                    if d.is_finite() && d > 1e-6 {
                        steps.push(d);
                    }
                }
            }
        }
        let cell_size = (2.0 * median(&steps).unwrap_or(0.0)).max(1e-5);
        let scale = median(
            &points
                .iter()
                .map(|p| (p - origin).norm())
                .collect::<Vec<_>>(),
        )
        .unwrap_or(0.0)
        .max(1e-6);
        let mut reliable = Vec::new();
        let mut depths = vec![0.0; cloud.patches()];
        for &i in &valid {
            let view = i / (cloud.rows * cloud.columns);
            let local = i % (cloud.rows * cloud.columns);
            let camera = cloud.poses[view].local(cloud.maps[i]);
            let k = &cloud.intrinsics[view];
            let z = camera.z.max(1e-8);
            let projected = [
                (k.fx * camera.x + k.cx * camera.z) / z,
                (k.fy * camera.y + k.cy * camera.z) / z,
            ];
            let source = [
                ((local % cloud.columns) as f64 + 0.5) * PATCH as f64,
                ((local / cloud.columns) as f64 + 0.5) * PATCH as f64,
            ];
            let error = (projected[0] - source[0]).hypot(projected[1] - source[1]);
            depths[i] = camera.z;
            if camera.z > 0.0 && error <= PATCH as f64 {
                reliable.push(i);
            }
        }
        Some(Chunk {
            cloud,
            origin,
            cell_size,
            scale,
            valid,
            finite: finite_at,
            reliable,
            depths,
        })
    }

    /// The patches of the chunk's finite points within `radius` across of `(x, y)`.
    pub fn heights_near(&self, x: f64, y: f64, radius: f64) -> Vec<f64> {
        self.finite
            .iter()
            .map(|i| self.cloud.maps[*i])
            .filter(|p| (p.x - x).hypot(p.y - y) <= radius)
            .map(|p| p.z)
            .collect()
    }

    /// The head's inputs for a region centred at `center`: its query and every view that sees
    /// it, in view order; `None` when no view does or a value is not finite.
    pub fn region(&self, center: Vec3) -> Option<RegionFeatures> {
        let cloud = self.cloud;
        let (views, rows, columns) = (cloud.views, cloud.rows, cloud.columns);
        let scale = self.scale;
        let radius = self.cell_size;

        // pack_current_region_inputs
        let local: Vec<Vec3> = self
            .valid
            .iter()
            .map(|i| cloud.maps[*i])
            .filter(|p| (p - center).norm() <= radius)
            .map(|p| p - center)
            .collect();
        let (moments, normal) = if local.len() >= 3 {
            let (values, axes) = eigh(&covariance(&local));
            let values = values.map(|v| v.max(0.0));
            let total = values.sum().max(1e-12);
            let moments = values / total;
            let mut normal = if (values[1] - values[0]) / total > 1e-6 {
                axes.column(0).into_owned()
            } else {
                Vec3::zeros()
            };
            let largest = (0..3).fold(0, |best, k| {
                if normal[k].abs() > normal[best].abs() {
                    k
                } else {
                    best
                }
            });
            if normal[largest] < 0.0 {
                normal = -normal;
            }
            (moments, normal)
        } else {
            (Vec3::zeros(), Vec3::zeros())
        };
        let offset = (center - self.origin) / scale;
        let mut query = vec![
            offset.x,
            offset.y,
            offset.z,
            moments.x,
            moments.y,
            moments.z,
            normal.x,
            normal.y,
            normal.z,
            radius / scale,
        ];

        let observations = cloud.observe(center);
        let mut slots: Vec<Option<ViewSlot>> = vec![None; views];
        for observation in observations.iter().filter(|o| o.projectable()) {
            let view = observation.view;
            let [horizontal, vertical] = observation.uv_fraction;
            let (px, py) = (
                horizontal * columns as f64 - 0.5,
                vertical * rows as f64 - 0.5,
            );
            let (column, row) = (px.floor(), py.floor());
            if !(0.0 <= column
                && column < (columns - 1) as f64
                && 0.0 <= row
                && row < (rows - 1) as f64)
            {
                continue;
            }
            let (column, row) = (column as usize, row as usize);
            let weights = bilinear(px - column as f64, py - row as f64).map(|w| w as f32);
            let quad = cloud.quad(view, row, column);
            let pose = &cloud.poses[view];
            let relative = pose.centre - center;
            let distance = relative.norm().max(1e-8);
            let direction = -relative / distance;
            let optical = pose.rotation.column(2).into_owned();
            let error = observation.relative_depth_error;
            let confidence = median(&quad.map(|i| cloud.conf[i])).unwrap_or(f64::NAN);
            let r = relative / scale;
            slots[view] = Some(ViewSlot {
                tokens: cloud.blend(&quad, &weights),
                pose: [
                    r.x,
                    r.y,
                    r.z,
                    direction.x,
                    direction.y,
                    direction.z,
                    distance / scale,
                    optical.dot(&direction),
                    horizontal,
                    vertical,
                ],
                quality: [
                    sign(error) * log1p(error.abs()),
                    log1p(error.abs()),
                    log1p(observation.depth_range.max(0.0)),
                    sigmoid(confidence),
                ],
                evidence: [0.0; 4],
            });
        }

        // pack_source_supported_inputs
        let near: Vec<usize> = self
            .reliable
            .iter()
            .copied()
            .filter(|i| (cloud.maps[*i] - center).norm() <= radius)
            .collect();
        let per_view = rows * columns;
        for view in 0..views {
            if slots[view].is_some() {
                continue;
            }
            let mut candidates: Vec<(f64, usize)> = near
                .iter()
                .filter(|i| *i / per_view == view)
                .map(|i| ((cloud.maps[*i] - center).norm(), *i))
                .collect();
            if candidates.is_empty() {
                continue;
            }
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
            let selected: Vec<usize> = candidates.iter().take(4).map(|(_, i)| *i).collect();
            let pose = &cloud.poses[view];
            let expected = pose.local(center).z;
            if expected <= 0.0 {
                continue;
            }
            let n = selected.len();
            let Some(mean_tokens) = mean_of(cloud, &selected) else {
                continue;
            };
            let representative = selected.iter().map(|i| cloud.maps[*i]).sum::<Vec3>() / n as f64;
            let relative = pose.centre - representative;
            let distance = relative.norm().max(1e-8);
            let direction = -relative / distance;
            let local: Vec<usize> = selected.iter().map(|i| i % per_view).collect();
            let mean = |values: Vec<f64>| values.iter().sum::<f64>() / values.len() as f64;
            let uv = [
                (mean(local.iter().map(|l| (l % columns) as f64).collect()) + 0.5) / columns as f64,
                (mean(local.iter().map(|l| (l / columns) as f64).collect()) + 0.5) / rows as f64,
            ];
            let depths: Vec<f64> = selected.iter().map(|i| self.depths[*i]).collect();
            let error = (mean(depths.clone()) - expected) / expected;
            let (low, high) = depths
                .iter()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(l, h), v| {
                    (l.min(*v), h.max(*v))
                });
            let spread = (high - low) / expected;
            let scalar = median(&selected.iter().map(|i| cloud.conf[*i]).collect::<Vec<_>>())
                .unwrap_or(f64::NAN);
            let r = relative / scale;
            let optical = pose.rotation.column(2).into_owned();
            slots[view] = Some(ViewSlot {
                tokens: mean_tokens,
                pose: [
                    r.x,
                    r.y,
                    r.z,
                    direction.x,
                    direction.y,
                    direction.z,
                    distance / scale,
                    optical.dot(&direction),
                    uv[0],
                    uv[1],
                ],
                quality: [
                    sign(error) * log1p(error.abs()),
                    log1p(error.abs()),
                    log1p(spread),
                    sigmoid(scalar),
                ],
                evidence: [0.0; 4],
            });
        }

        // current_geometry_evidence
        let region = self.evidence(center, &observations, &mut slots)?;
        query.extend(region);
        debug_assert_eq!(query.len(), QUERY_DIM);
        let views_out: Vec<ViewFeatures> = slots
            .into_iter()
            .flatten()
            .map(ViewSlot::features)
            .collect();
        if views_out.is_empty() || !query.iter().all(|v| v.is_finite()) {
            return None;
        }
        let all_finite = views_out.iter().all(|v| {
            v.pose_geometry
                .iter()
                .chain(&v.quality_geometry)
                .all(|x| x.is_finite())
        });
        all_finite.then(|| RegionFeatures {
            query: query.iter().map(|v| *v as f32).collect(),
            views: views_out,
        })
    }

    /// The 22 region values of upstream's evidence, and each observed view's four, written into
    /// the views that keep a slot.
    fn evidence(
        &self,
        center: Vec3,
        observations: &[Observation],
        slots: &mut [Option<ViewSlot>],
    ) -> Option<Vec<f64>> {
        let cloud = self.cloud;
        let (views, rows, columns) = (cloud.views, cloud.rows, cloud.columns);
        let diagonal = ((columns * PATCH) as f64)
            .hypot((rows * PATCH) as f64)
            .max(1.0);
        let count = |status| observations.iter().filter(|o| o.status == status).count();
        let compared: Vec<&Observation> = observations
            .iter()
            .filter(|o| o.status == Status::Compared)
            .collect();
        let anchor = self
            .finite
            .iter()
            .min_by(|a, b| {
                (cloud.maps[**a] - center)
                    .norm_squared()
                    .total_cmp(&(cloud.maps[**b] - center).norm_squared())
            })
            .map(|i| i / (rows * columns));
        let anchor_uv = anchor.and_then(|view| cloud.project(center, view));
        let (mut depth_errors, mut xyz_errors, mut roundtrips) =
            (Vec::new(), Vec::new(), Vec::new());
        let (mut consistent_views, mut consistent_depths) = (Vec::new(), Vec::new());
        for observation in observations.iter().filter(|o| o.projectable()) {
            let view = observation.view;
            let pixel = [
                observation.uv_fraction[0] * columns as f64 - 0.5,
                observation.uv_fraction[1] * rows as f64 - 0.5,
            ];
            let (column, line) = (pixel[0].floor(), pixel[1].floor());
            if column < 0.0 || line < 0.0 {
                return None;
            }
            let (column, line) = (column as usize, line as usize);
            if column + 1 >= columns || line + 1 >= rows {
                return None;
            }
            let weights = bilinear(pixel[0] - column as f64, pixel[1] - line as f64);
            let matched: Vec3 = cloud
                .quad(view, line, column)
                .iter()
                .zip(weights)
                .map(|(i, w)| cloud.maps[*i] * w)
                .sum();
            let delta = cloud.poses[view].rotation.transpose() * (matched - center);
            let depth = observation.expected_depth;
            let xyz_error = delta.norm() / depth;
            let lateral = delta.x.hypot(delta.y) / depth;
            let roundtrip = match (anchor, anchor_uv) {
                (Some(anchor), Some(at)) => cloud
                    .project(matched, anchor)
                    .map(|back| (back[0] - at[0]).hypot(back[1] - at[1]) / diagonal),
                _ => None,
            };
            if let Some(slot) = &mut slots[view] {
                slot.evidence = [
                    log1p(xyz_error),
                    log1p(lateral),
                    log1p(roundtrip.unwrap_or(0.0)),
                    if roundtrip.is_some() { 1.0 } else { 0.0 },
                ];
            }
            if observation.status != Status::Compared {
                continue;
            }
            depth_errors.push(observation.relative_depth_error.abs());
            xyz_errors.push(xyz_error);
            if let Some(roundtrip) = roundtrip {
                roundtrips.push(roundtrip);
            }
            if observation.relative_depth_error.abs() <= 0.02 {
                consistent_views.push(view);
                consistent_depths.push(depth);
            }
        }
        let (mut direction_spread, mut baseline) = (0.0, 0.0);
        if consistent_views.len() >= 2 {
            let cameras: Vec<Vec3> = consistent_views
                .iter()
                .map(|v| cloud.poses[*v].centre)
                .collect();
            let mean_direction = cameras
                .iter()
                .map(|c| {
                    let d = c - center;
                    d / d.norm().max(1e-9)
                })
                .sum::<Vec3>()
                / cameras.len() as f64;
            direction_spread = (1.0 - mean_direction.norm()).clamp(0.0, 1.0);
            let mut upper = Vec::new();
            for a in 0..cameras.len() {
                for b in a + 1..cameras.len() {
                    upper.push((cameras[a] - cameras[b]).norm());
                }
            }
            baseline = quantile(&upper, 0.9).unwrap_or(0.0)
                / median(&consistent_depths).unwrap_or(0.0).max(1e-6);
        }
        let quantiles = |values: &[f64]| match (quantile(values, 0.5), quantile(values, 0.9)) {
            (Some(a), Some(b)) => [log1p(a), log1p(b)],
            _ => [0.0, 0.0],
        };
        let n = views as f64;
        let compared_count = compared.len();
        let denominator = compared_count.max(1) as f64;
        let projectable = (compared_count + count(Status::DepthBoundary)) as f64;
        let within = |t: f64| {
            compared
                .iter()
                .filter(|o| o.relative_depth_error.abs() <= t)
                .count() as f64
        };
        let positive = compared
            .iter()
            .filter(|o| o.relative_depth_error > 0.05)
            .count() as f64;
        let occluded = compared
            .iter()
            .filter(|o| o.relative_depth_error < -0.05)
            .count() as f64;
        let mut region = vec![
            projectable / n,
            log1p(projectable),
            compared_count as f64 / n,
            count(Status::DepthBoundary) as f64 / n,
            count(Status::Behind) as f64 / n,
            count(Status::Outside) as f64 / n,
            count(Status::Invalid) as f64 / n,
            within(0.01) / denominator,
            within(0.02) / denominator,
            within(0.05) / denominator,
            positive / denominator,
            occluded / denominator,
        ];
        region.extend(quantiles(&depth_errors));
        region.extend(quantiles(&xyz_errors));
        region.extend(quantiles(&roundtrips));
        region.extend([
            direction_spread,
            log1p(baseline),
            if compared_count > 0 { 1.0 } else { 0.0 },
            if anchor_uv.is_some() { 1.0 } else { 0.0 },
        ]);
        region.iter().all(|v| v.is_finite()).then_some(region)
    }
}

/// Upstream takes the mean of the recovered patches' tokens, `sample.mean(0)`.
fn mean_of(cloud: &Cloud<'_>, patches: &[usize]) -> Option<[Vec<f32>; 4]> {
    if patches.is_empty() {
        return None;
    }
    let mean = |tokens: &[f32], dim: usize| {
        let mut out = vec![0f32; dim];
        for patch in patches {
            for (o, v) in out.iter_mut().zip(cloud.token(tokens, *patch, dim)) {
                *o += v;
            }
        }
        out.iter()
            .map(|v| v / patches.len() as f32)
            .collect::<Vec<f32>>()
    };
    Some([
        mean(cloud.point, TOKEN_DIM),
        mean(cloud.confidence, TOKEN_DIM),
        mean(cloud.dino, TOKEN_DIM),
        mean(cloud.rgb, RGB_DIM),
    ])
}

#[derive(Debug, Clone)]
struct ViewSlot {
    tokens: [Vec<f32>; 4],
    pose: [f64; 10],
    quality: [f64; 4],
    evidence: [f64; 4],
}

impl ViewSlot {
    fn features(self) -> ViewFeatures {
        let [point, confidence, dino, rgb_stats] = self.tokens;
        let narrow = |values: &[f64]| values.iter().map(|v| *v as f32).collect::<Vec<f32>>();
        ViewFeatures {
            point,
            confidence,
            dino,
            pose_geometry: narrow(&self.pose),
            quality_geometry: narrow(&[self.quality.as_slice(), self.evidence.as_slice()].concat()),
            rgb_stats,
        }
    }
}
