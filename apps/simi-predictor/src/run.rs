//! One helper run on the GPU: photos into chunks, DINO and the Pi3X backbone per chunk, the chunk
//! placed on the recorded camera positions, each region's features, and the head.
//!
//! Every step is the same math as `export/reference.py`, which runs it with the PyTorch models on
//! the CPU for row P16.

use std::path::{Path, PathBuf};

use capture_quality::{PredictorParams, PredictorRequest, RegionError};
use ndarray::{Array4, ArrayViewD, Axis};
use ort::session::{RunOptions, Session};
use ort::value::Tensor;

use crate::chunks::{self, Chunk};
use crate::features::{self, Cloud, Intrinsics, Pose};
use crate::geometry::{Enu, Mat3, Similarity, Vec3, median, orthogonalize, umeyama};
use crate::head::{HEAD_OUTPUT, HeadInputs, RegionFeatures};
use crate::photo::{self, PATCH};
use crate::session::{Options, cuda_session_with};

/// Regions per head run.
pub const HEAD_BATCH: usize = 64;
/// A region's centre is lifted to the median height of the chunk's points within the first of
/// these fractions of its cell across that holds at least [`MIN_SURFACE_POINTS`]. Widening, not
/// giving up, keeps a region at the cloud's thin edge on the surface: a centre left at the
/// request's ground height can sit metres off Pi3X's surface and lose every point of its query.
const SURFACE_RADII: [f64; 3] = [0.5, 1.0, 2.0];
const MIN_SURFACE_POINTS: usize = 3;

/// Why a run gave no scores.
#[derive(Debug, Clone, PartialEq)]
pub enum RunError {
    OutOfMemory,
    Failed(String),
}

impl From<ort::Error> for RunError {
    fn from(error: ort::Error) -> RunError {
        RunError::from_message(error.to_string())
    }
}

impl RunError {
    /// ONNX Runtime reports a CUDA allocation failure only in its message text.
    fn from_message(text: String) -> RunError {
        let lower = text.to_ascii_lowercase();
        if [
            "out of memory",
            "failed to allocate",
            "alloc_failed",
            "memoryallocation",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        {
            RunError::OutOfMemory
        } else {
            RunError::Failed(text)
        }
    }
}

struct Sessions {
    dino: Session,
    backbone: Session,
    head: Session,
    shrink: RunOptions,
}

/// The photos of the request with a recorded position, in the run's frame.
struct Placed {
    /// Index into the request's images.
    image: usize,
    at: Vec3,
}

fn frame(request: &PredictorRequest) -> Option<(Enu, Vec<Placed>)> {
    let positions: Vec<(usize, [f64; 3])> = request
        .images
        .iter()
        .enumerate()
        .filter_map(|(i, image)| {
            let p = image.record.position.as_ref()?;
            [p.lat_deg, p.lon_deg, p.h_ellipsoid_m]
                .iter()
                .all(|v| v.is_finite())
                .then_some((i, [p.lat_deg, p.lon_deg, p.h_ellipsoid_m]))
        })
        .collect();
    if positions.is_empty() {
        return None;
    }
    let n = positions.len() as f64;
    let mean = |k: usize| positions.iter().map(|(_, p)| p[k]).sum::<f64>() / n;
    let enu = Enu::at(mean(0), mean(1), mean(2));
    let placed = positions
        .into_iter()
        .map(|(image, p)| Placed {
            image,
            at: enu.of(p[0], p[1], p[2]),
        })
        .collect();
    Some((enu, placed))
}

/// Scores every region of `request`; `images` are its photos' files in request order.
pub fn run(
    request: &PredictorRequest,
    images: &[PathBuf],
    models: &Path,
) -> Result<Vec<RegionError>, RunError> {
    let mut errors: Vec<Option<f64>> = vec![None; request.regions.len()];
    let answer = |errors: Vec<Option<f64>>| {
        request
            .regions
            .iter()
            .zip(errors)
            .map(|(region, error)| RegionError {
                id: region.id,
                error,
            })
            .collect()
    };
    let Some((enu, placed)) = frame(request) else {
        return Ok(answer(errors));
    };
    if placed.len() < 3 || request.regions.is_empty() {
        return Ok(answer(errors));
    }
    let first = std::fs::read(&images[placed[0].image])
        .map_err(|error| RunError::Failed(error.to_string()))?;
    let (w0, h0) = photo::dimensions(&first).map_err(RunError::Failed)?;
    let (width, height) = photo::run_size(w0, h0, request.level.long_edge_px);
    let (rows, columns) = (height / PATCH, width / PATCH);
    if rows < 2 || columns < 2 {
        return Err(RunError::Failed(format!("{width}x{height} is too small")));
    }
    let xy: Vec<[f64; 2]> = placed.iter().map(|p| [p.at.x, p.at.y]).collect();
    let chunks = chunks::chunks(&xy, request.level.views_per_chunk as usize);
    let views = chunks[0].views.len();
    let mut assigned: Vec<Vec<usize>> = vec![Vec::new(); chunks.len()];
    let centres: Vec<Vec3> = request
        .regions
        .iter()
        .map(|r| enu.of(r.at.lat, r.at.lon, r.ground_h_ellipsoid_m))
        .collect();
    for (r, centre) in centres.iter().enumerate() {
        if let Some(c) = chunks::chunk_of(&chunks, &xy, [centre.x, centre.y]) {
            assigned[c].push(r);
        }
    }
    let memory_limit = usize::try_from(request.level.vram_bytes).ok();
    let options = Options { memory_limit };
    let to_i64 = |v: usize| i64::try_from(v).unwrap_or(i64::MAX);
    let head_views = PredictorParams::v1().max_views_per_region as usize;
    let mut shrink = RunOptions::new()?;
    shrink.set("memory.enable_memory_arena_shrinkage", "gpu:0")?;
    let mut sessions = Sessions {
        dino: cuda_session_with(
            &models.join("dino.onnx"),
            &[
                ("views", to_i64(views)),
                ("height", to_i64(height)),
                ("width", to_i64(width)),
            ],
            options,
        )?,
        backbone: cuda_session_with(
            &models.join("backbone.onnx"),
            &[
                ("views", to_i64(views)),
                ("rows", to_i64(rows)),
                ("columns", to_i64(columns)),
            ],
            options,
        )?,
        head: cuda_session_with(
            &models.join("head.onnx"),
            &[
                ("regions", to_i64(HEAD_BATCH)),
                ("views", to_i64(head_views)),
            ],
            options,
        )?,
        shrink,
    };
    for (chunk, regions) in chunks.iter().zip(&assigned) {
        if regions.is_empty() {
            continue;
        }
        let scored = score_chunk(
            &mut sessions,
            chunk,
            &placed,
            images,
            (width, height),
            regions,
            &centres,
            request,
            head_views,
        )?;
        for (r, error) in regions.iter().zip(scored) {
            errors[*r] = error;
        }
    }
    Ok(answer(errors))
}

fn extract(view: &ArrayViewD<'_, f32>) -> Vec<f32> {
    view.iter().copied().collect()
}

#[allow(clippy::too_many_arguments)]
fn score_chunk(
    sessions: &mut Sessions,
    chunk: &Chunk,
    placed: &[Placed],
    images: &[PathBuf],
    (width, height): (usize, usize),
    regions: &[usize],
    centres: &[Vec3],
    request: &PredictorRequest,
    head_views: usize,
) -> Result<Vec<Option<f64>>, RunError> {
    let views = chunk.views.len();
    let (rows, columns) = (height / PATCH, width / PATCH);
    let mut pixels = Array4::<f32>::zeros((views, 3, height, width));
    for (v, index) in chunk.views.iter().enumerate() {
        let planar =
            photo::load(&images[placed[*index].image], width, height).map_err(RunError::Failed)?;
        let flat = ndarray::ArrayView3::from_shape((3, height, width), &planar.data)
            .map_err(|error| RunError::Failed(error.to_string()))?;
        pixels.index_axis_mut(Axis(0), v).assign(&flat);
    }
    let (tokens, rgb) = {
        let outputs = sessions.dino.run_with_options(
            ort::inputs! { "images" => Tensor::from_array(pixels)? },
            &sessions.shrink,
        )?;
        (
            extract(&outputs["tokens"].try_extract_array::<f32>()?),
            extract(&outputs["rgb_stats"].try_extract_array::<f32>()?),
        )
    };
    let token_array = Array4::from_shape_vec((views, rows, columns, 1024), tokens.clone())
        .map_err(|error| RunError::Failed(error.to_string()))?;
    let outputs = sessions.backbone.run_with_options(
        ort::inputs! { "tokens" => Tensor::from_array(token_array)? },
        &sessions.shrink,
    )?;
    let point = extract(&outputs["point_tokens"].try_extract_array::<f32>()?);
    let confidence = extract(&outputs["conf_tokens"].try_extract_array::<f32>()?);
    let local = extract(&outputs["local_points"].try_extract_array::<f32>()?);
    let conf = extract(&outputs["conf"].try_extract_array::<f32>()?);
    let rotation = extract(&outputs["rotation"].try_extract_array::<f32>()?);
    let translation = extract(&outputs["translation"].try_extract_array::<f32>()?);
    drop(outputs);
    let targets: Vec<Vec3> = chunk.views.iter().map(|i| placed[*i].at).collect();
    let Some(cloud) = place(
        views,
        (rows, columns),
        &Raw {
            local: &local,
            conf: &conf,
            rotation: &rotation,
            translation: &translation,
        },
        &targets,
        [&point, &confidence, &tokens, &rgb],
    ) else {
        return Ok(vec![None; regions.len()]);
    };
    let Some(geometry) = features::Chunk::new(&cloud) else {
        return Ok(vec![None; regions.len()]);
    };
    let found: Vec<Option<RegionFeatures>> = regions
        .iter()
        .map(|r| {
            let centre = surface(&geometry, centres[*r], request.regions[*r].size_m);
            geometry.region(centre)
        })
        .collect();
    let mut scored = vec![None; regions.len()];
    let live: Vec<usize> = (0..found.len()).filter(|i| found[*i].is_some()).collect();
    for batch in live.chunks(HEAD_BATCH) {
        let mut features: Vec<RegionFeatures> = batch
            .iter()
            .map(|i| found[*i].clone().expect("live regions have features"))
            .collect();
        while features.len() < HEAD_BATCH {
            features.push(features[0].clone());
        }
        let inputs = HeadInputs::pad(&features, head_views)
            .map_err(|error| RunError::Failed(format!("{error:?}")))?;
        let outputs = sessions.head.run(ort::inputs! {
            "point_features" => Tensor::from_array(inputs.point_features)?,
            "confidence_features" => Tensor::from_array(inputs.confidence_features)?,
            "dino_features" => Tensor::from_array(inputs.dino_features)?,
            "pose_geometry_features" => Tensor::from_array(inputs.pose_geometry_features)?,
            "quality_geometry_features" => Tensor::from_array(inputs.quality_geometry_features)?,
            "rgb_stats" => Tensor::from_array(inputs.rgb_stats)?,
            "query_features" => Tensor::from_array(inputs.query_features)?,
            "view_mask" => Tensor::from_array(inputs.view_mask)?,
        })?;
        let total = extract(&outputs[HEAD_OUTPUT].try_extract_array::<f32>()?);
        for (slot, value) in batch.iter().zip(total) {
            scored[*slot] = Some(f64::from(value)).filter(|v| v.is_finite());
        }
    }
    Ok(scored)
}

/// The backbone's outputs for one chunk, as flat arrays.
struct Raw<'a> {
    /// `[views, rows, columns, 3]`, camera frame.
    local: &'a [f32],
    /// `[views, rows, columns]`, logits.
    conf: &'a [f32],
    /// `[views, 3, 3]`, raw.
    rotation: &'a [f32],
    /// `[views, 3]`.
    translation: &'a [f32],
}

/// Pi3X's chunk placed by the similarity of its camera centres to the recorded ones, with each
/// view's intrinsics read off its own rays. `None` when the similarity is undetermined.
fn place<'a>(
    views: usize,
    (rows, columns): (usize, usize),
    raw: &Raw<'_>,
    targets: &[Vec3],
    [point, confidence, dino, rgb]: [&'a [f32]; 4],
) -> Option<Cloud<'a>> {
    let per_view = rows * columns;
    let mut rotations = Vec::with_capacity(views);
    let mut centres = Vec::with_capacity(views);
    for v in 0..views {
        let r = &raw.rotation[v * 9..v * 9 + 9];
        let m = Mat3::from_row_slice(&r.iter().map(|x| f64::from(*x)).collect::<Vec<_>>());
        rotations.push(orthogonalize(&m)?);
        let t = &raw.translation[v * 3..v * 3 + 3];
        centres.push(Vec3::new(f64::from(t[0]), f64::from(t[1]), f64::from(t[2])));
    }
    let similarity: Similarity = umeyama(&centres, targets)?;
    let mut maps = Vec::with_capacity(views * per_view);
    let mut conf = Vec::with_capacity(views * per_view);
    let mut poses = Vec::with_capacity(views);
    let mut intrinsics = Vec::with_capacity(views);
    for v in 0..views {
        let mut rays_x = Vec::new();
        let mut rays_y = Vec::new();
        for p in 0..per_view {
            let i = v * per_view + p;
            let l = &raw.local[i * 3..i * 3 + 3];
            let local = Vec3::new(f64::from(l[0]), f64::from(l[1]), f64::from(l[2]));
            let world = similarity.apply(rotations[v] * local + centres[v]);
            maps.push(if world.iter().all(|x| x.is_finite()) {
                world
            } else {
                Vec3::repeat(f64::NAN)
            });
            conf.push(f64::from(raw.conf[i]));
            if local.z > 1e-6 && local.iter().all(|x| x.is_finite()) {
                let (x, y) = (p % columns, p / columns);
                rays_x.push((local.x / local.z, (x * PATCH + PATCH / 2) as f64));
                rays_y.push((local.y / local.z, (y * PATCH + PATCH / 2) as f64));
            }
        }
        let (fx, cx) = line_fit(&rays_x)?;
        let (fy, cy) = line_fit(&rays_y)?;
        intrinsics.push(Intrinsics { fx, fy, cx, cy });
        poses.push(Pose {
            rotation: similarity.rotation * rotations[v],
            centre: similarity.apply(centres[v]),
        });
    }
    Some(Cloud {
        views,
        rows,
        columns,
        maps,
        conf,
        poses,
        intrinsics,
        point,
        confidence,
        dino,
        rgb,
    })
}

/// `pixel = focal · ray + centre` by least squares; `None` without two distinct rays.
fn line_fit(pairs: &[(f64, f64)]) -> Option<(f64, f64)> {
    let n = pairs.len() as f64;
    if pairs.len() < 2 {
        return None;
    }
    let (ma, mu) = (
        pairs.iter().map(|p| p.0).sum::<f64>() / n,
        pairs.iter().map(|p| p.1).sum::<f64>() / n,
    );
    let var: f64 = pairs.iter().map(|p| (p.0 - ma).powi(2)).sum();
    let cov: f64 = pairs.iter().map(|p| (p.0 - ma) * (p.1 - mu)).sum();
    if var <= 1e-18 {
        return None;
    }
    let focal = cov / var;
    (focal.is_finite() && focal > 0.0).then_some((focal, mu - focal * ma))
}

/// The region's centre on the chunk's surface: its height the median of the points near it
/// across, when there are enough of them within [`SURFACE_RADII`].
fn surface(chunk: &features::Chunk<'_>, centre: Vec3, size_m: f64) -> Vec3 {
    SURFACE_RADII
        .iter()
        .map(|factor| chunk.heights_near(centre.x, centre.y, factor * size_m))
        .find(|heights| heights.len() >= MIN_SURFACE_POINTS)
        .and_then(|heights| median(&heights))
        .map_or(centre, |z| Vec3::new(centre.x, centre.y, z))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rays_give_back_the_intrinsics() {
        let pairs: Vec<(f64, f64)> = (0..10)
            .map(|i| {
                let ray = -0.5 + f64::from(i) * 0.1;
                (ray, 400.0 * ray + 259.0)
            })
            .collect();
        let (f, c) = line_fit(&pairs).unwrap();
        assert!((f - 400.0).abs() < 1e-9 && (c - 259.0).abs() < 1e-9);
        assert_eq!(line_fit(&[(0.1, 3.0)]), None);
    }

    #[test]
    fn memory_errors_are_out_of_memory() {
        let oom = RunError::from_message(
            "Failed to allocate memory for requested buffer of size 123".to_owned(),
        );
        assert_eq!(oom, RunError::OutOfMemory);
        assert!(matches!(
            RunError::from_message("Invalid input name".to_owned()),
            RunError::Failed(_)
        ));
    }
}
