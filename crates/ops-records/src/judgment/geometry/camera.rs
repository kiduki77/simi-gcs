//! Where a photo lands on the ground: the camera axes from the vehicle and gimbal attitude, the
//! ground quad of a photo, and the ground point under a spot of the image.
//!
//! The ground is a plane at home height (no terrain). Offsets are (east, north) metres from the
//! point right under the camera. Axes are NED unit vectors.

use crate::judgment::vocabulary::{CameraPointing, CameraSource};

/// Below the horizon by less than this, a corner ray does not count as reaching the ground: the
/// quad would stretch over kilometres and mean nothing.
pub const HORIZON_MARGIN_DEG: f64 = 5.0;

/// (east, north) metres from the point under the camera.
pub type GroundOffset = [f64; 2];

/// `(w, x, y, z)`.
pub type Quaternion = [f64; 4];

type Vec3 = [f64; 3];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraMount {
    Gimbal,
    Fixed,
}

/// Where the camera came from: the registry at flight time, or registered after the flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrySource {
    Registry,
    RegistryAfterFlight,
}

impl RegistrySource {
    pub fn source(self) -> CameraSource {
        match self {
            Self::Registry => CameraSource::Registry,
            Self::RegistryAfterFlight => CameraSource::RegistryAfterFlight,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureCamera {
    pub hfov_deg: f64,
    pub vfov_deg: f64,
    /// Unknown when the registry holds only the field of view: no GSD then.
    pub image_width_px: Option<u32>,
    /// The photo scale (f/H) needs it. Unknown without a sensor spec.
    pub focal_length_mm: Option<f64>,
    pub mount: CameraMount,
    pub source: RegistrySource,
    /// The registry held only the horizontal field of view; the vertical one is the image
    /// aspect's guess.
    pub vfov_assumed: bool,
}

impl CaptureCamera {
    /// The angle one pixel spans across the image, as a tangent. `None` without the pixel count.
    pub fn ifov(&self) -> Option<f64> {
        self.image_width_px
            .map(|width| 2.0 * tan_half(self.hfov_deg) / f64::from(width))
    }
}

/// `tan(fov / 2)` of a field of view in degrees.
pub fn tan_half(fov_deg: f64) -> f64 {
    (fov_deg.to_radians() / 2.0).tan()
}

/// `Mixed`: roll and pitch are earth-referenced and yaw is vehicle-referenced. `Unknown` is turned
/// as earth-referenced: the tilt does not depend on the yaw reference, and callers do not trust
/// the heading of an unknown frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GimbalFrame {
    Earth,
    Mixed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GimbalAttitude {
    pub q: Quaternion,
    pub frame: GimbalFrame,
    /// The turn rate between the samples around it, on the gimbal's own axes. `None` when the
    /// gimbal channel was not dense enough to tell.
    pub rate_rad_s: Option<[f64; 3]>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraPose {
    pub vehicle_q: Quaternion,
    /// Only in bundles with a gimbal channel.
    pub gimbal: Option<GimbalAttitude>,
}

/// NED unit vectors: `boresight` is the image centre, `right` and `up` the image's right and up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraAxes {
    pub boresight: Vec3,
    pub right: Vec3,
    pub up: Vec3,
}

impl CameraAxes {
    pub fn off_nadir_deg(&self) -> f64 {
        self.boresight[2].clamp(-1.0, 1.0).acos().to_degrees()
    }
}

pub fn camera_pointing(camera: Option<&CaptureCamera>, gimbal_measured: bool) -> CameraPointing {
    if gimbal_measured {
        return CameraPointing::MeasuredGimbal;
    }
    match camera {
        Some(camera) if camera.mount == CameraMount::Fixed => CameraPointing::BodyFixed,
        _ => CameraPointing::AssumedNadir,
    }
}

/// `None` when the gimbal was measured but this pose has no gimbal sample.
pub fn camera_axes(pose: &CameraPose, pointing: CameraPointing) -> Option<CameraAxes> {
    match pointing {
        CameraPointing::BodyFixed => {
            // Pointing straight down from the body: image up is the vehicle's nose, image right
            // its right side.
            let r = rotation(pose.vehicle_q);
            Some(CameraAxes {
                boresight: column(&r, 2),
                right: column(&r, 1),
                up: column(&r, 0),
            })
        }
        CameraPointing::AssumedNadir => {
            let yaw = euler_zyx(pose.vehicle_q).2;
            Some(CameraAxes {
                boresight: [0.0, 0.0, 1.0],
                right: [-yaw.sin(), yaw.cos(), 0.0],
                up: [yaw.cos(), yaw.sin(), 0.0],
            })
        }
        CameraPointing::MeasuredGimbal => {
            let gimbal = pose.gimbal?;
            let r = match gimbal.frame {
                GimbalFrame::Mixed => {
                    let (roll, pitch, yaw) = euler_zyx(gimbal.q);
                    from_euler_zyx(roll, pitch, euler_zyx(pose.vehicle_q).2 + yaw)
                }
                GimbalFrame::Earth | GimbalFrame::Unknown => rotation(gimbal.q),
            };
            // At gimbal zero the camera looks along the gimbal's x; image right is y, image up -z.
            let down = column(&r, 2);
            Some(CameraAxes {
                boresight: column(&r, 0),
                right: column(&r, 1),
                up: [-down[0], -down[1], -down[2]],
            })
        }
    }
}

/// Where a ray from a camera `height_m` above the ground plane meets it. `None` when the camera is
/// not above the ground or the ray is not far enough below the horizon.
pub fn ground_offset(ray: Vec3, height_m: f64) -> Option<GroundOffset> {
    let norm = (ray[0] * ray[0] + ray[1] * ray[1] + ray[2] * ray[2]).sqrt();
    if height_m <= 0.0 || norm == 0.0 || ray[2] / norm < HORIZON_MARGIN_DEG.to_radians().sin() {
        return None;
    }
    let reach = height_m / ray[2];
    Some([ray[1] * reach, ray[0] * reach])
}

/// The ground corners of a photo: top left, top right, bottom right, bottom left.
pub fn footprint_offsets(
    axes: &CameraAxes,
    camera: &CaptureCamera,
    height_m: f64,
) -> Option<[GroundOffset; 4]> {
    let across = (camera.hfov_deg.to_radians() / 2.0).tan();
    let along = (camera.vfov_deg.to_radians() / 2.0).tan();
    let mut corners = [[0.0; 2]; 4];
    for (corner, (right, up)) in
        corners
            .iter_mut()
            .zip([(-1.0, 1.0), (1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)])
    {
        *corner = ground_offset(sight(axes, right * across, up * along), height_m)?;
    }
    Some(corners)
}

/// The ray through an image spot given as fractions of the frame (top left 0, 0). A frame of
/// another aspect ratio than the photo takes its vertical view from that ratio.
pub fn pixel_ray(
    axes: &CameraAxes,
    camera: &CaptureCamera,
    centre_x: f64,
    centre_y: f64,
    aspect: f64,
) -> Vec3 {
    let across = (camera.hfov_deg.to_radians() / 2.0).tan();
    let along = across / aspect;
    sight(
        axes,
        (2.0 * centre_x - 1.0) * across,
        (1.0 - 2.0 * centre_y) * along,
    )
}

/// (image width, image height) on the ground in metres, looking straight down.
pub fn nadir_footprint_size_m(camera: &CaptureCamera, altitude_m: f64) -> (f64, f64) {
    (
        2.0 * altitude_m * (camera.hfov_deg.to_radians() / 2.0).tan(),
        2.0 * altitude_m * (camera.vfov_deg.to_radians() / 2.0).tan(),
    )
}

/// `(roll, pitch, yaw)` in radians.
pub fn euler_zyx(q: Quaternion) -> (f64, f64, f64) {
    let [w, x, y, z] = q;
    let roll = (2.0 * (w * x + y * z)).atan2(1.0 - 2.0 * (x * x + y * y));
    let pitch = (2.0 * (w * y - z * x)).clamp(-1.0, 1.0).asin();
    let yaw = (2.0 * (w * z + x * y)).atan2(1.0 - 2.0 * (y * y + z * z));
    (roll, pitch, yaw)
}

fn sight(axes: &CameraAxes, right: f64, up: f64) -> Vec3 {
    std::array::from_fn(|i| axes.boresight[i] + right * axes.right[i] + up * axes.up[i])
}

fn column(m: &[Vec3; 3], j: usize) -> Vec3 {
    [m[0][j], m[1][j], m[2][j]]
}

fn rotation(q: Quaternion) -> [Vec3; 3] {
    let [w, x, y, z] = q;
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - w * z),
            2.0 * (x * z + w * y),
        ],
        [
            2.0 * (x * y + w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - w * x),
        ],
        [
            2.0 * (x * z - w * y),
            2.0 * (y * z + w * x),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

fn from_euler_zyx(roll: f64, pitch: f64, yaw: f64) -> [Vec3; 3] {
    let (cr, sr, cp, sp, cy, sy) = (
        roll.cos(),
        roll.sin(),
        pitch.cos(),
        pitch.sin(),
        yaw.cos(),
        yaw.sin(),
    );
    [
        [cy * cp, cy * sp * sr - sy * cr, cy * sp * cr + sy * sr],
        [sy * cp, sy * sp * sr + cy * cr, sy * sp * cr - cy * sr],
        [-sp, cp * sr, cp * cr],
    ]
}
