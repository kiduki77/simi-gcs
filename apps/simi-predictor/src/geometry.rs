//! The local frame and the small linear algebra of the pipeline: WGS84 to a local east-north-up
//! frame, the similarity that places a Pi3X chunk on the recorded camera positions, the camera
//! head's rotation, and the numpy statistics the OpenFlyScan features are made of.

use nalgebra::{Matrix3, SVD, SymmetricEigen, Vector3};

pub type Vec3 = Vector3<f64>;
pub type Mat3 = Matrix3<f64>;

const WGS84_A: f64 = 6_378_137.0;
const WGS84_F: f64 = 1.0 / 298.257_223_563;

fn ecef(lat_deg: f64, lon_deg: f64, h_m: f64) -> Vec3 {
    let e2 = WGS84_F * (2.0 - WGS84_F);
    let (lat, lon) = (lat_deg.to_radians(), lon_deg.to_radians());
    let n = WGS84_A / (1.0 - e2 * lat.sin().powi(2)).sqrt();
    Vec3::new(
        (n + h_m) * lat.cos() * lon.cos(),
        (n + h_m) * lat.cos() * lon.sin(),
        (n * (1.0 - e2) + h_m) * lat.sin(),
    )
}

/// East-north-up metres about a geodetic origin.
#[derive(Debug, Clone, Copy)]
pub struct Enu {
    origin: Vec3,
    rotation: Mat3,
}

impl Enu {
    pub fn at(lat_deg: f64, lon_deg: f64, h_m: f64) -> Enu {
        let (lat, lon) = (lat_deg.to_radians(), lon_deg.to_radians());
        let rotation = Mat3::new(
            -lon.sin(),
            lon.cos(),
            0.0,
            -lat.sin() * lon.cos(),
            -lat.sin() * lon.sin(),
            lat.cos(),
            lat.cos() * lon.cos(),
            lat.cos() * lon.sin(),
            lat.sin(),
        );
        Enu {
            origin: ecef(lat_deg, lon_deg, h_m),
            rotation,
        }
    }

    pub fn of(&self, lat_deg: f64, lon_deg: f64, h_m: f64) -> Vec3 {
        self.rotation * (ecef(lat_deg, lon_deg, h_m) - self.origin)
    }
}

/// `target ≈ scale · rotation · source + translation`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Similarity {
    pub scale: f64,
    pub rotation: Mat3,
    pub translation: Vec3,
}

impl Similarity {
    pub fn apply(&self, point: Vec3) -> Vec3 {
        self.scale * (self.rotation * point) + self.translation
    }
}

/// The target spread's second axis must be at least this fraction of its first: cameras along
/// one line leave the roll about that line unknown.
const MIN_SPREAD_RATIO: f64 = 0.05;

/// Umeyama's least-squares similarity from `source` to `target`, or `None` for fewer than three
/// pairs or targets along one line.
pub fn umeyama(source: &[Vec3], target: &[Vec3]) -> Option<Similarity> {
    let n = source.len();
    if n < 3 || target.len() != n {
        return None;
    }
    let mean = |points: &[Vec3]| points.iter().sum::<Vec3>() / n as f64;
    let (mu_s, mu_t) = (mean(source), mean(target));
    let mut covariance = Mat3::zeros();
    let mut spread = Mat3::zeros();
    let mut variance = 0.0;
    for (s, t) in source.iter().zip(target) {
        let (x, y) = (s - mu_s, t - mu_t);
        covariance += y * x.transpose();
        spread += y * y.transpose();
        variance += x.norm_squared();
    }
    covariance /= n as f64;
    variance /= n as f64;
    let mut axes = SymmetricEigen::new(spread).eigenvalues.as_slice().to_vec();
    axes.sort_by(|a, b| b.total_cmp(a));
    if variance <= 1e-12 || axes[0] <= 0.0 || (axes[1].max(0.0) / axes[0]).sqrt() < MIN_SPREAD_RATIO
    {
        return None;
    }
    let svd = SVD::new(covariance, true, true);
    let (u, v_t) = (svd.u?, svd.v_t?);
    let mut signs = Vec3::new(1.0, 1.0, 1.0);
    if u.determinant() * v_t.determinant() < 0.0 {
        let smallest = svd
            .singular_values
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.total_cmp(b.1))
            .map_or(2, |(i, _)| i);
        signs[smallest] = -1.0;
    }
    let rotation = u * Mat3::from_diagonal(&signs) * v_t;
    let scale = svd.singular_values.dot(&signs) / variance;
    let translation = mu_t - scale * (rotation * mu_s);
    (scale.is_finite() && scale > 0.0).then_some(Similarity {
        scale,
        rotation,
        translation,
    })
}

/// The camera head's raw 3x3 made a rotation, as upstream `CameraHead.svd_orthogonalize`: rows
/// normalised, then the nearest rotation of its transpose.
pub fn orthogonalize(raw: &Mat3) -> Option<Mat3> {
    let mut m = *raw;
    for mut row in m.row_iter_mut() {
        let norm = row.norm().max(1e-12);
        row /= norm;
    }
    let svd = SVD::new(m.transpose(), true, true);
    let (u, v_t) = (svd.u?, svd.v_t?);
    let v = v_t.transpose();
    let det = (v * u.transpose()).determinant();
    let mut v = v;
    let last = v.column(2) * det;
    v.set_column(2, &last);
    let rotation = v * u.transpose();
    rotation.iter().all(|x| x.is_finite()).then_some(rotation)
}

/// numpy's `median`: the mean of the middle two of an even count. `None` when empty.
pub fn median(values: &[f64]) -> Option<f64> {
    quantile(values, 0.5)
}

/// numpy's default `quantile`: linear between the closest ranks. `None` when empty.
pub fn quantile(values: &[f64], q: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let at = q * (sorted.len() - 1) as f64;
    let low = at.floor() as usize;
    let high = (low + 1).min(sorted.len() - 1);
    let fraction = at - low as f64;
    Some(sorted[low] + (sorted[high] - sorted[low]) * fraction)
}

/// The per-axis median of points.
pub fn median_point(points: &[Vec3]) -> Option<Vec3> {
    let axis = |k: usize| median(&points.iter().map(|p| p[k]).collect::<Vec<_>>());
    Some(Vec3::new(axis(0)?, axis(1)?, axis(2)?))
}

/// numpy's `cov` of points (rows are observations), divided by `n - 1`.
pub fn covariance(points: &[Vec3]) -> Mat3 {
    let n = points.len() as f64;
    let mean = points.iter().sum::<Vec3>() / n;
    let mut c = Mat3::zeros();
    for p in points {
        let d = p - mean;
        c += d * d.transpose();
    }
    c / (n - 1.0)
}

/// The eigenvalues ascending and their unit eigenvectors as columns, as numpy's `eigh`.
pub fn eigh(m: &Mat3) -> (Vec3, Mat3) {
    let eigen = SymmetricEigen::new(*m);
    let mut order = [0usize, 1, 2];
    order.sort_by(|a, b| eigen.eigenvalues[*a].total_cmp(&eigen.eigenvalues[*b]));
    let values = Vec3::new(
        eigen.eigenvalues[order[0]],
        eigen.eigenvalues[order[1]],
        eigen.eigenvalues[order[2]],
    );
    let vectors = Mat3::from_columns(&[
        eigen.eigenvectors.column(order[0]).into_owned(),
        eigen.eigenvectors.column(order[1]).into_owned(),
        eigen.eigenvectors.column(order[2]).into_owned(),
    ]);
    (values, vectors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn umeyama_recovers_a_similarity() {
        let rotation = nalgebra::Rotation3::from_euler_angles(0.3, -0.2, 1.1).into_inner();
        let truth = Similarity {
            scale: 7.5,
            rotation,
            translation: Vec3::new(10.0, -4.0, 2.0),
        };
        let source = vec![
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(1.0, 0.2, 0.0),
            Vec3::new(0.3, 1.0, 0.1),
            Vec3::new(-0.5, 0.4, 0.3),
        ];
        let target: Vec<Vec3> = source.iter().map(|p| truth.apply(*p)).collect();
        let found = umeyama(&source, &target).unwrap();
        assert!((found.scale - truth.scale).abs() < 1e-9);
        assert!((found.rotation - truth.rotation).norm() < 1e-9);
        assert!((found.translation - truth.translation).norm() < 1e-9);
    }

    #[test]
    fn cameras_along_one_line_are_refused() {
        let source: Vec<Vec3> = (0..5).map(|i| Vec3::new(f64::from(i), 0.0, 0.0)).collect();
        let target: Vec<Vec3> = (0..5)
            .map(|i| Vec3::new(0.0, 2.0 * f64::from(i), 1.0))
            .collect();
        assert!(umeyama(&source, &target).is_none());
    }

    #[test]
    fn orthogonalize_keeps_a_rotation_and_fixes_a_scaled_one() {
        let rotation = nalgebra::Rotation3::from_euler_angles(0.1, 0.5, -0.7).into_inner();
        let found = orthogonalize(&(rotation * 3.0)).unwrap();
        assert!((found - rotation).norm() < 1e-9);
        assert!((found.determinant() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn statistics_follow_numpy() {
        assert_eq!(median(&[3.0, 1.0, 2.0, 10.0]), Some(2.5));
        assert_eq!(quantile(&[1.0, 2.0, 3.0, 4.0, 5.0], 0.9), Some(4.6));
        assert_eq!(median(&[]), None);
        let (values, vectors) = eigh(&Mat3::from_diagonal(&Vec3::new(3.0, 1.0, 2.0)));
        assert_eq!(values, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(vectors.column(0).abs(), Vec3::new(0.0, 1.0, 0.0));
    }

    #[test]
    fn enu_is_east_north_up() {
        let enu = Enu::at(37.5, 127.0, 50.0);
        let east = enu.of(37.5, 127.001, 50.0);
        let north = enu.of(37.501, 127.0, 50.0);
        let up = enu.of(37.5, 127.0, 60.0);
        assert!(east.x > 80.0 && east.y.abs() < 0.1);
        assert!(north.y > 100.0 && north.x.abs() < 0.1);
        assert!((up.z - 10.0).abs() < 1e-6);
    }
}
