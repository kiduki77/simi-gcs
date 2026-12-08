//! Pixel to ground with its uncertainty (`dxsky_geo/locate.py`).

use super::camera::{CameraModel, Grade, Intrinsics, normalized_to_pixel, pixel_to_optical_ray};
use super::frames::optical_to_ned;
use super::ground::{LevelGround, intersect_level};
use super::linalg::{
    ZERO, add, clamp_like_python, mat_mul, mat_vec, nonneg, norm, scale, small_rotation, sub,
    sym2_eigen, unit,
};
use super::pose::{Platform, Ray};
use super::wgs84::{Geodetic, LocalNed, geodetic_to_ecef};
use super::{GeoError, Mat3, Vec3};

const DEFAULT_MIN_DEPRESSION_DEG: f64 = 10.0;
const FOV_ONLY_PRINCIPAL_POINT_FRACTION: f64 = 0.02;
const FOV_ONLY_RADIAL_BOUND: f64 = 0.05;
// Central-difference step as a fraction of each sigma.
const STEP: f64 = 1e-2;

/// One-sigma random errors and systematic bounds. Bounds add linearly to the random part, not in
/// quadrature.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ErrorBudget {
    pub vehicle_attitude_sigma_rad: Vec3,
    pub gimbal_attitude_sigma_rad: Vec3,
    pub horizontal_sigma_m: f64,
    pub vertical_sigma_m: f64,
    pub time_sigma_s: f64,
    pub velocity_ned_mps: Vec3,
    pub angular_rate_ned_rps: Vec3,
    pub mount_sigma_rad: Vec3,
    pub lever_arm_sigma_m: Vec3,
    pub pixel_sigma_px: f64,
    pub mount_bound_rad: f64,
    pub lever_arm_bound_m: f64,
    /// `None` takes the grade's default: 2% of the larger image side for fov_only, else 0.
    pub principal_point_bound_px: Option<f64>,
    /// `None` takes the grade's default: 0.05 for fov_only, else 0.
    pub radial_distortion_bound: Option<f64>,
    pub min_depression_deg: f64,
}

impl Default for ErrorBudget {
    fn default() -> Self {
        Self {
            vehicle_attitude_sigma_rad: ZERO,
            gimbal_attitude_sigma_rad: ZERO,
            horizontal_sigma_m: 0.0,
            vertical_sigma_m: 0.0,
            time_sigma_s: 0.0,
            velocity_ned_mps: ZERO,
            angular_rate_ned_rps: ZERO,
            mount_sigma_rad: ZERO,
            lever_arm_sigma_m: ZERO,
            pixel_sigma_px: 0.0,
            mount_bound_rad: 0.0,
            lever_arm_bound_m: 0.0,
            principal_point_bound_px: None,
            radial_distortion_bound: None,
            min_depression_deg: DEFAULT_MIN_DEPRESSION_DEG,
        }
    }
}

/// A point in the contract's `0..1` image coordinates, top-left edge origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImagePoint {
    pub nx: f64,
    pub ny: f64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RandomSource {
    VehicleAttitude,
    GimbalAttitude,
    Position,
    Time,
    Mount,
    LeverArm,
    Pixel,
    Ground,
}

impl RandomSource {
    pub const fn name(self) -> &'static str {
        match self {
            Self::VehicleAttitude => "vehicle_attitude",
            Self::GimbalAttitude => "gimbal_attitude",
            Self::Position => "position",
            Self::Time => "time",
            Self::Mount => "mount",
            Self::LeverArm => "lever_arm",
            Self::Pixel => "pixel",
            Self::Ground => "ground",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystematicSource {
    Mount,
    LeverArm,
    PrincipalPoint,
    Distortion,
}

impl SystematicSource {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mount => "mount",
            Self::LeverArm => "lever_arm",
            Self::PrincipalPoint => "principal_point",
            Self::Distortion => "distortion",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RandomTerm {
    pub source: RandomSource,
    /// `[NN, NE, EE]`, m².
    pub cov_ne: [f64; 3],
    pub sigma_d_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SystematicTerm {
    pub source: SystematicSource,
    pub horizontal_m: f64,
    pub vertical_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ellipse {
    pub semi_major_m: f64,
    pub semi_minor_m: f64,
    /// Clockwise from true north, `[0, 180)`.
    pub major_azimuth_deg: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BearingOnlyReason {
    LowDepression,
    NoIntersection,
}

impl BearingOnlyReason {
    pub const fn name(self) -> &'static str {
        match self {
            Self::LowDepression => "low_depression",
            Self::NoIntersection => "no_intersection",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PositionFix {
    pub point: Geodetic,
    pub slant_range_m: f64,
    /// `[NN, NE, EE]`, m².
    pub cov_ne: [f64; 3],
    pub sigma_d_m: f64,
    pub ellipse95: Ellipse,
    pub random_terms: Vec<RandomTerm>,
    pub systematic_terms: Vec<SystematicTerm>,
}

impl PositionFix {
    pub fn systematic_horizontal_m(&self) -> f64 {
        self.systematic_terms
            .iter()
            .fold(0.0, |sum, t| sum + t.horizontal_m)
    }

    pub fn systematic_vertical_m(&self) -> f64 {
        self.systematic_terms
            .iter()
            .fold(0.0, |sum, t| sum + t.vertical_m)
    }

    /// First of the largest, as Python's `max`.
    pub fn dominant_random(&self) -> Option<RandomSource> {
        let key = |t: &RandomTerm| t.cov_ne[0] + t.cov_ne[2];
        first_max(&self.random_terms, key).map(|t| t.source)
    }

    pub fn dominant_systematic(&self) -> Option<SystematicSource> {
        first_max(&self.systematic_terms, |t| t.horizontal_m).map(|t| t.source)
    }
}

fn first_max<T>(items: &[T], key: impl Fn(&T) -> f64) -> Option<&T> {
    let (first, rest) = items.split_first()?;
    Some(rest.iter().fold(
        first,
        |best, item| {
            if key(item) > key(best) { item } else { best }
        },
    ))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The ray is reported without a point.
    BearingOnly(BearingOnlyReason),
    Position(PositionFix),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Localization {
    pub ray: Ray,
    pub bearing_deg: f64,
    pub depression_deg: f64,
    pub outcome: Outcome,
}

impl Localization {
    /// `(h_acc, v_acc)` in metres for `CAMERA_TRACKING_GEO_STATUS`. `None` means do not send: an
    /// unknown accuracy is never reported as 0.
    pub fn geo_status_accuracy(&self) -> Option<(f64, f64)> {
        let Outcome::Position(fix) = &self.outcome else {
            return None;
        };
        let [nn, ne, ee] = fix.cov_ne;
        let (major, _, _) = sym2_eigen(nn, ne, ee);
        let h = nonneg(major).sqrt() + fix.systematic_horizontal_m();
        let v = fix.sigma_d_m + fix.systematic_vertical_m();
        (h.is_finite() && v.is_finite()).then_some((h, v))
    }
}

/// One perturbation of every input the chain reads. Each error component is a unit `Delta` scaled by
/// the probe step.
#[derive(Debug, Clone, Copy, Default)]
struct Delta {
    att: Vec3,
    gim: Vec3,
    pos: Vec3,
    dt: f64,
    mount: Vec3,
    arm: Vec3,
    px: [f64; 2],
    ground: f64,
}

impl Delta {
    fn scaled(self, h: f64) -> Self {
        Self {
            att: scale(self.att, h),
            gim: scale(self.gim, h),
            pos: scale(self.pos, h),
            dt: self.dt * h,
            mount: scale(self.mount, h),
            arm: scale(self.arm, h),
            px: [self.px[0] * h, self.px[1] * h],
            ground: self.ground * h,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Component {
    unit: Delta,
    sigma: f64,
}

fn axis_deltas(select: fn(&mut Delta) -> &mut Vec3) -> [Delta; 3] {
    [0, 1, 2].map(|i| {
        let mut delta = Delta::default();
        select(&mut delta)[i] = 1.0;
        delta
    })
}

fn vec_components(select: fn(&mut Delta) -> &mut Vec3, sigmas: Vec3) -> Vec<Component> {
    axis_deltas(select)
        .into_iter()
        .zip(sigmas)
        .map(|(unit, sigma)| Component { unit, sigma })
        .collect()
}

fn pixel_deltas() -> [Delta; 2] {
    [[1.0, 0.0], [0.0, 1.0]].map(|px| Delta {
        px,
        ..Delta::default()
    })
}

fn random_sources(budget: &ErrorBudget, ground_sigma: f64) -> Vec<(RandomSource, Vec<Component>)> {
    let (hs, vs) = (budget.horizontal_sigma_m, budget.vertical_sigma_m);
    let single = |unit: Delta, sigma: f64| vec![Component { unit, sigma }];
    let pixel = pixel_deltas()
        .into_iter()
        .map(|unit| Component {
            unit,
            sigma: budget.pixel_sigma_px,
        })
        .collect();
    vec![
        (
            RandomSource::VehicleAttitude,
            vec_components(|d| &mut d.att, budget.vehicle_attitude_sigma_rad),
        ),
        (
            RandomSource::GimbalAttitude,
            vec_components(|d| &mut d.gim, budget.gimbal_attitude_sigma_rad),
        ),
        (
            RandomSource::Position,
            vec_components(|d| &mut d.pos, [hs, hs, vs]),
        ),
        (
            RandomSource::Time,
            single(
                Delta {
                    dt: 1.0,
                    ..Delta::default()
                },
                budget.time_sigma_s,
            ),
        ),
        (
            RandomSource::Mount,
            vec_components(|d| &mut d.mount, budget.mount_sigma_rad),
        ),
        (
            RandomSource::LeverArm,
            vec_components(|d| &mut d.arm, budget.lever_arm_sigma_m),
        ),
        (RandomSource::Pixel, pixel),
        (
            RandomSource::Ground,
            single(
                Delta {
                    ground: 1.0,
                    ..Delta::default()
                },
                ground_sigma,
            ),
        ),
    ]
}

fn probe_step(sigma: f64) -> f64 {
    if sigma.is_finite() {
        sigma * STEP
    } else {
        1e-3
    }
}

fn inf_or_zero(x: f64) -> f64 {
    if x.abs() > 1e-12 { f64::INFINITY } else { 0.0 }
}

/// The pixel-to-ground chain at one pixel, re-evaluated under perturbations.
struct Chain<'a> {
    platform: &'a Platform,
    intr: Intrinsics,
    u: f64,
    v: f64,
    ground: &'a LevelGround,
    budget: &'a ErrorBudget,
    r_b2n: Mat3,
    r_g: Mat3,
    r_mount: Mat3,
    r_base: Mat3,
    vehicle_frame: LocalNed,
}

impl Chain<'_> {
    fn ray(&self, d: &Delta) -> Result<Ray, GeoError> {
        let r_b2n = mat_mul(self.r_b2n, small_rotation(d.att));
        let r_g = mat_mul(self.r_g, small_rotation(d.gim));
        let r_mount = mat_mul(self.r_mount, small_rotation(d.mount));
        let mut r = optical_to_ned(r_b2n, r_g, self.platform.gimbal.frame, r_mount, self.r_base);
        if d.dt != 0.0 {
            r = mat_mul(
                small_rotation(scale(self.budget.angular_rate_ned_rps, d.dt)),
                r,
            );
        }
        let optical = pixel_to_optical_ray(&self.intr, self.u + d.px[0], self.v + d.px[1])?;
        let direction_ned = unit(mat_vec(r, optical))?;
        let arm = mat_vec(r_b2n, add(self.platform.mounting.lever_arm_body_m, d.arm));
        let offset = add(add(arm, d.pos), scale(self.budget.velocity_ned_mps, d.dt));
        let origin = if offset == ZERO {
            self.platform.vehicle.position
        } else {
            self.vehicle_frame.to_geodetic(offset)?
        };
        Ok(Ray {
            origin,
            direction_ned,
        })
    }

    fn point(&self, d: &Delta) -> Result<Option<Geodetic>, GeoError> {
        let ray = self.ray(d)?;
        intersect_level(
            ray.origin,
            ray.direction_ned,
            self.ground.height_m() + d.ground,
        )
    }

    /// Central difference of the point in NED at `target`; `None` when either side misses the ground.
    fn point_derivative(
        &self,
        target: &LocalNed,
        unit: Delta,
        h: f64,
    ) -> Result<Option<Vec3>, GeoError> {
        let plus = self.point(&unit.scaled(h))?;
        let minus = self.point(&unit.scaled(-h))?;
        Ok(plus.zip(minus).map(|(plus, minus)| {
            scale(
                sub(target.to_ned(plus), target.to_ned(minus)),
                1.0 / (2.0 * h),
            )
        }))
    }
}

/// Locates one pixel on the ground with a first-order (central difference) error propagation.
/// Below `budget.min_depression_deg`, or when the ray misses the ground, only the ray is reported.
pub fn locate(
    platform: &Platform,
    camera: &CameraModel,
    zoom: Option<f64>,
    pixel: ImagePoint,
    ground: &LevelGround,
    budget: &ErrorBudget,
) -> Result<Localization, GeoError> {
    let mut intr = camera.at_zoom(zoom)?;
    if (intr.width(), intr.height()) != (pixel.width, pixel.height) {
        intr = intr.scaled_to(pixel.width, pixel.height)?;
    }
    let (u, v) = normalized_to_pixel(pixel.nx, pixel.ny, pixel.width, pixel.height);
    let chain = Chain {
        platform,
        intr,
        u,
        v,
        ground,
        budget,
        r_b2n: platform.vehicle.q_body_to_ned.to_mat(),
        r_g: platform.gimbal.q.to_mat(),
        r_mount: platform.mounting.mount_q.to_mat(),
        r_base: platform.mounting.base_q.to_mat(),
        vehicle_frame: LocalNed::new(platform.vehicle.position),
    };
    let nominal = Delta::default();
    let ray = chain.ray(&nominal)?;
    let d = ray.direction_ned;
    let bearing = d[1].atan2(d[0]).to_degrees().rem_euclid(360.0);
    let bearing_deg = if bearing >= 360.0 { 0.0 } else { bearing };
    let depression_deg = clamp_like_python(d[2], -1.0, 1.0).asin().to_degrees();
    let low = depression_deg < budget.min_depression_deg;
    let point = if low { None } else { chain.point(&nominal)? };
    let Some(point) = point else {
        let reason = if low {
            BearingOnlyReason::LowDepression
        } else {
            BearingOnlyReason::NoIntersection
        };
        return Ok(Localization {
            ray,
            bearing_deg,
            depression_deg,
            outcome: Outcome::BearingOnly(reason),
        });
    };

    let target = LocalNed::new(point);
    let mut random_terms = Vec::new();
    for (source, components) in random_sources(budget, ground.sigma_m()) {
        let (mut nn, mut ne, mut ee, mut dd) = (0.0, 0.0, 0.0, 0.0);
        for Component { unit, sigma } in components {
            let h = probe_step(sigma);
            // A zero or subnormal step divides to infinity and the difference to NaN. Such a sigma
            // moves the point by nothing measurable, so it adds nothing.
            if !h.is_normal() {
                continue;
            }
            let Some(j) = chain.point_derivative(&target, unit, h)? else {
                (nn, ee, dd) = (f64::INFINITY, f64::INFINITY, f64::INFINITY);
                continue;
            };
            if sigma.is_finite() {
                let g = scale(j, sigma);
                nn += g[0] * g[0];
                ne += g[0] * g[1];
                ee += g[1] * g[1];
                dd += g[2] * g[2];
            } else {
                nn += inf_or_zero(j[0]);
                ee += inf_or_zero(j[1]);
                dd += inf_or_zero(j[2]);
            }
        }
        if nn != 0.0 || ee != 0.0 || dd != 0.0 {
            random_terms.push(RandomTerm {
                source,
                cov_ne: [nn, ne, ee],
                sigma_d_m: dd.sqrt(),
            });
        }
    }

    let cov_ne = [0, 1, 2].map(|i| random_terms.iter().fold(0.0, |s, t| s + t.cov_ne[i]));
    let sigma_d_m = random_terms
        .iter()
        .fold(0.0, |s, t| s + t.sigma_d_m * t.sigma_d_m)
        .sqrt();
    let systematic_terms = systematic(&chain, &target, camera.grade(), u, v)?;
    let slant_range_m = norm(sub(geodetic_to_ecef(ray.origin), geodetic_to_ecef(point)));
    Ok(Localization {
        ray,
        bearing_deg,
        depression_deg,
        outcome: Outcome::Position(PositionFix {
            point,
            slant_range_m,
            cov_ne,
            sigma_d_m,
            ellipse95: ellipse95(cov_ne),
            random_terms,
            systematic_terms,
        }),
    })
}

fn ellipse95(cov: [f64; 3]) -> Ellipse {
    let [nn, ne, ee] = cov;
    let (major, minor, angle) = sym2_eigen(nn, ne, ee);
    if !cov.iter().all(|c| c.is_finite()) {
        return Ellipse {
            semi_major_m: f64::INFINITY,
            semi_minor_m: f64::INFINITY,
            major_azimuth_deg: 0.0,
        };
    }
    // sqrt of the chi-square 95% quantile with 2 degrees of freedom.
    let k = (-2.0 * 0.05_f64.ln()).sqrt();
    Ellipse {
        semi_major_m: k * nonneg(major).sqrt(),
        semi_minor_m: k * nonneg(minor).sqrt(),
        major_azimuth_deg: angle.to_degrees().rem_euclid(180.0),
    }
}

/// Worst-case (horizontal, vertical) displacement for a bound `b` on a parameter whose Jacobian columns
/// are `columns`.
fn bound(columns: &[Vec3], b: f64) -> (f64, f64) {
    if b == 0.0 || columns.is_empty() {
        return (0.0, 0.0);
    }
    let sum = |f: fn(&Vec3) -> f64| columns.iter().fold(0.0, |s, c| s + f(c));
    let (major, _, _) = sym2_eigen(
        sum(|c| c[0] * c[0]),
        sum(|c| c[0] * c[1]),
        sum(|c| c[1] * c[1]),
    );
    let sv_h = nonneg(major).sqrt();
    let sv_v = sum(|c| c[2] * c[2]).sqrt();
    if !b.is_finite() {
        return (inf_or_zero(sv_h), inf_or_zero(sv_v));
    }
    (sv_h * b, sv_v * b)
}

fn systematic(
    chain: &Chain<'_>,
    target: &LocalNed,
    grade: Grade,
    u: f64,
    v: f64,
) -> Result<Vec<SystematicTerm>, GeoError> {
    let (budget, intr) = (chain.budget, &chain.intr);
    let fov_only = grade == Grade::FovOnly;
    let principal_point = budget.principal_point_bound_px.unwrap_or(if fov_only {
        FOV_ONLY_PRINCIPAL_POINT_FRACTION * f64::from(intr.width().max(intr.height()))
    } else {
        0.0
    });
    let k = budget.radial_distortion_bound.unwrap_or(if fov_only {
        FOV_ONLY_RADIAL_BOUND
    } else {
        0.0
    });
    let (dx, dy) = (u - intr.cx(), v - intr.cy());
    let r_px = dx.hypot(dy);

    let mut probes: Vec<(SystematicSource, Vec<Delta>, f64, f64)> = vec![
        (
            SystematicSource::Mount,
            axis_deltas(|d| &mut d.mount).to_vec(),
            1e-5,
            budget.mount_bound_rad,
        ),
        (
            SystematicSource::LeverArm,
            axis_deltas(|d| &mut d.arm).to_vec(),
            1e-3,
            budget.lever_arm_bound_m,
        ),
        (
            SystematicSource::PrincipalPoint,
            pixel_deltas().to_vec(),
            1e-2,
            principal_point,
        ),
    ];
    if k != 0.0 && r_px > 0.0 {
        let (nx, ny) = (dx / intr.fx(), dy / intr.fy());
        let radial_px = k * (nx * nx + ny * ny) * r_px;
        let radial = Delta {
            px: [dx / r_px, dy / r_px],
            ..Delta::default()
        };
        probes.push((SystematicSource::Distortion, vec![radial], 1e-2, radial_px));
    }

    let mut terms = Vec::new();
    for (source, units, h, b) in probes {
        if b == 0.0 {
            continue;
        }
        let columns: Option<Vec<Vec3>> = units
            .into_iter()
            .map(|unit| chain.point_derivative(target, unit, h))
            .collect::<Result<_, _>>()?;
        let (horizontal_m, vertical_m) = columns
            .as_deref()
            .map_or((f64::INFINITY, f64::INFINITY), |c| bound(c, b));
        terms.push(SystematicTerm {
            source,
            horizontal_m,
            vertical_m,
        });
    }
    Ok(terms)
}
