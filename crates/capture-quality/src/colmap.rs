//! COLMAP 4.x sparse models: `cameras.bin`, `images.bin` and `points3D.bin` of `sparse/<n>/`.
//! Little-endian, as COLMAP's `WriteBinaryLittleEndian` writes them. `images.bin` lists only the
//! registered images, so a photo missing from it did not register. `rigs.bin` and `frames.bin`
//! are not read: every capture here is one camera per frame.

use std::fs;
use std::path::Path;

/// One `points3D.bin` entry's `point3D_id` slot that names no point.
const NO_POINT: u64 = u64::MAX;

#[derive(Debug, Clone, PartialEq)]
pub struct SparseModel {
    pub cameras: Vec<SparseCamera>,
    pub images: Vec<RegisteredImage>,
    pub points: Vec<SparsePoint>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SparseCamera {
    pub id: u32,
    pub model: CameraModel,
    pub width: u64,
    pub height: u64,
    pub params: Vec<f64>,
}

impl SparseCamera {
    /// The focal length in pixels; the mean of `fx` and `fy` for models with two.
    pub fn focal_px(&self) -> f64 {
        if self.model.single_focal() {
            self.params[0]
        } else {
            (self.params[0] + self.params[1]) / 2.0
        }
    }
}

/// COLMAP's camera models by `model_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraModel {
    SimplePinhole,
    Pinhole,
    SimpleRadial,
    Radial,
    OpenCv,
    OpenCvFisheye,
    FullOpenCv,
    Fov,
    SimpleRadialFisheye,
    RadialFisheye,
    ThinPrismFisheye,
    RadTanThinPrismFisheye,
}

impl CameraModel {
    fn from_id(id: i32) -> Option<CameraModel> {
        use CameraModel::*;
        Some(match id {
            0 => SimplePinhole,
            1 => Pinhole,
            2 => SimpleRadial,
            3 => Radial,
            4 => OpenCv,
            5 => OpenCvFisheye,
            6 => FullOpenCv,
            7 => Fov,
            8 => SimpleRadialFisheye,
            9 => RadialFisheye,
            10 => ThinPrismFisheye,
            11 => RadTanThinPrismFisheye,
            _ => return None,
        })
    }

    pub fn params(self) -> usize {
        use CameraModel::*;
        match self {
            SimplePinhole => 3,
            Pinhole | SimpleRadial | SimpleRadialFisheye => 4,
            Radial | Fov | RadialFisheye => 5,
            OpenCv | OpenCvFisheye => 8,
            FullOpenCv | ThinPrismFisheye => 12,
            RadTanThinPrismFisheye => 16,
        }
    }

    fn single_focal(self) -> bool {
        use CameraModel::*;
        matches!(
            self,
            SimplePinhole | SimpleRadial | Radial | SimpleRadialFisheye | RadialFisheye
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredImage {
    pub id: u32,
    pub name: String,
    pub camera_id: u32,
    /// `cam_from_world` rotation, `[w, x, y, z]`.
    pub q: [f64; 4],
    /// `cam_from_world` translation.
    pub t: [f64; 3],
    /// Its keypoints that belong to a 3D point.
    pub observations: u32,
}

impl RegisteredImage {
    /// The projection centre in model coordinates, `-Rᵀ t`.
    pub fn centre(&self) -> [f64; 3] {
        let r = rotation(self.q);
        let t = self.t;
        [0, 1, 2].map(|i| -(r[0][i] * t[0] + r[1][i] * t[1] + r[2][i] * t[2]))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SparsePoint {
    pub id: u64,
    pub xyz: [f64; 3],
    /// Mean reprojection error, pixels.
    pub error_px: f64,
    /// The images that see it, one entry per observation.
    pub track: Vec<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum ColmapError {
    #[error("{file}: {source}")]
    Io {
        file: &'static str,
        source: std::io::Error,
    },
    #[error("{file}: ends inside a record")]
    Truncated { file: &'static str },
    #[error("{file}: {count} records cannot fit in the file")]
    BadCount { file: &'static str, count: u64 },
    #[error("{file}: bytes after the last record")]
    TrailingBytes { file: &'static str },
    #[error("cameras.bin: unknown camera model id {0}")]
    UnknownCameraModel(i32),
    #[error("images.bin: image name is not UTF-8")]
    BadName,
    #[error("images.bin: image {image} names camera {camera}, which cameras.bin lacks")]
    UnknownCamera { image: u32, camera: u32 },
}

/// Reads `cameras.bin`, `images.bin` and `points3D.bin` from `dir`.
pub fn read_sparse(dir: &Path) -> Result<SparseModel, ColmapError> {
    let read = |file: &'static str| {
        fs::read(dir.join(file)).map_err(|source| ColmapError::Io { file, source })
    };
    parse_sparse(
        &read("cameras.bin")?,
        &read("images.bin")?,
        &read("points3D.bin")?,
    )
}

pub fn parse_sparse(
    cameras: &[u8],
    images: &[u8],
    points: &[u8],
) -> Result<SparseModel, ColmapError> {
    let cameras = parse_cameras(cameras)?;
    let images = parse_images(images)?;
    for image in &images {
        if !cameras.iter().any(|c| c.id == image.camera_id) {
            return Err(ColmapError::UnknownCamera {
                image: image.id,
                camera: image.camera_id,
            });
        }
    }
    Ok(SparseModel {
        cameras,
        images,
        points: parse_points(points)?,
    })
}

struct Reader<'a> {
    file: &'static str,
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ColmapError> {
        if self.bytes.len() < n {
            return Err(ColmapError::Truncated { file: self.file });
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ColmapError> {
        Ok(self.take(N)?.try_into().expect("take returns N bytes"))
    }

    fn u8(&mut self) -> Result<u8, ColmapError> {
        Ok(self.array::<1>()?[0])
    }

    fn u32(&mut self) -> Result<u32, ColmapError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32, ColmapError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, ColmapError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn f64(&mut self) -> Result<f64, ColmapError> {
        Ok(f64::from_le_bytes(self.array()?))
    }

    fn f64s<const N: usize>(&mut self) -> Result<[f64; N], ColmapError> {
        let mut out = [0.0; N];
        for v in &mut out {
            *v = self.f64()?;
        }
        Ok(out)
    }

    /// A record count, refused when that many records of `min_bytes` could not fit.
    fn count(&mut self, min_bytes: u64) -> Result<usize, ColmapError> {
        let count = self.u64()?;
        let room = self.bytes.len() as u64;
        if count.checked_mul(min_bytes).is_none_or(|need| need > room) {
            return Err(ColmapError::BadCount {
                file: self.file,
                count,
            });
        }
        Ok(count as usize)
    }

    fn finish(&self) -> Result<(), ColmapError> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(ColmapError::TrailingBytes { file: self.file })
        }
    }
}

fn parse_cameras(bytes: &[u8]) -> Result<Vec<SparseCamera>, ColmapError> {
    let mut r = Reader {
        file: "cameras.bin",
        bytes,
    };
    let count = r.count(4 + 4 + 8 + 8)?;
    let mut cameras = Vec::with_capacity(count);
    for _ in 0..count {
        let id = r.u32()?;
        let model_id = r.i32()?;
        let model =
            CameraModel::from_id(model_id).ok_or(ColmapError::UnknownCameraModel(model_id))?;
        let width = r.u64()?;
        let height = r.u64()?;
        let params = (0..model.params())
            .map(|_| r.f64())
            .collect::<Result<_, _>>()?;
        cameras.push(SparseCamera {
            id,
            model,
            width,
            height,
            params,
        });
    }
    r.finish()?;
    Ok(cameras)
}

fn parse_images(bytes: &[u8]) -> Result<Vec<RegisteredImage>, ColmapError> {
    let mut r = Reader {
        file: "images.bin",
        bytes,
    };
    let count = r.count(4 + 7 * 8 + 4 + 1 + 8)?;
    let mut images = Vec::with_capacity(count);
    for _ in 0..count {
        let id = r.u32()?;
        let q = r.f64s::<4>()?;
        let t = r.f64s::<3>()?;
        let camera_id = r.u32()?;
        let mut name = Vec::new();
        loop {
            match r.u8()? {
                0 => break,
                b => name.push(b),
            }
        }
        let name = String::from_utf8(name).map_err(|_| ColmapError::BadName)?;
        let points2d = r.count(8 + 8 + 8)?;
        let mut observations = 0;
        for _ in 0..points2d {
            r.take(16)?;
            if r.u64()? != NO_POINT {
                observations += 1;
            }
        }
        images.push(RegisteredImage {
            id,
            name,
            camera_id,
            q,
            t,
            observations,
        });
    }
    r.finish()?;
    Ok(images)
}

fn parse_points(bytes: &[u8]) -> Result<Vec<SparsePoint>, ColmapError> {
    let mut r = Reader {
        file: "points3D.bin",
        bytes,
    };
    let count = r.count(8 + 3 * 8 + 3 + 8 + 8)?;
    let mut points = Vec::with_capacity(count);
    for _ in 0..count {
        let id = r.u64()?;
        let xyz = r.f64s::<3>()?;
        r.take(3)?;
        let error_px = r.f64()?;
        let len = r.count(4 + 4)?;
        let mut track = Vec::with_capacity(len);
        for _ in 0..len {
            track.push(r.u32()?);
            r.u32()?;
        }
        points.push(SparsePoint {
            id,
            xyz,
            error_px,
            track,
        });
    }
    r.finish()?;
    Ok(points)
}

/// The rotation matrix of a `[w, x, y, z]` quaternion, normalised first.
pub(crate) fn rotation(q: [f64; 4]) -> [[f64; 3]; 3] {
    let n = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    let [w, x, y, z] = q.map(|v| v / n);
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
