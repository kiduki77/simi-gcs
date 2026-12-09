//! WGS84 longitude and latitude to and from UTM-K (EPSG:5179) with the sixth-order Krüger series
//! (Karney 2011, "Transverse Mercator with an accuracy of a few nanometers"), the series PROJ uses
//! for `tmerc`. Within Korea the round trip is well under a millimetre.
//!
//! UTM-K is Korea 2000 / Unified CS: GRS80, latitude of origin 38N, central meridian 127.5E, scale
//! 0.9996, false easting 1,000,000 m, false northing 2,000,000 m. Distances on this plane are grid
//! metres, which differ from ground metres by the scale factor (0.9996 to 1.0006 over Korea).

use std::sync::LazyLock;

/// WGS84 degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LonLat {
    pub lon: f64,
    pub lat: f64,
}

/// A point on the UTM-K plane: easting `x` and northing `y`, in metres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Utmk {
    pub x: f64,
    pub y: f64,
}

const A: f64 = 6_378_137.0;
const F: f64 = 1.0 / 298.257_222_101;
const K0: f64 = 0.9996;
const LAT0_DEG: f64 = 38.0;
const LON0_DEG: f64 = 127.5;
const FALSE_EASTING: f64 = 1_000_000.0;
const FALSE_NORTHING: f64 = 2_000_000.0;

/// The Krüger series coefficients of the GRS80 ellipsoid. Every Korean grid shares them.
struct Series {
    /// Eccentricity.
    e: f64,
    rectifying_radius: f64,
    alpha: [f64; 6],
    beta: [f64; 6],
}

static SERIES: LazyLock<Series> = LazyLock::new(series);

fn series() -> Series {
    let n = F / (2.0 - F);
    let n2 = n * n;
    let n3 = n2 * n;
    let n4 = n3 * n;
    let n5 = n4 * n;
    let n6 = n5 * n;
    let rectifying_radius = A / (1.0 + n) * (1.0 + n2 / 4.0 + n4 / 64.0 + n6 / 256.0);
    let alpha = [
        n / 2.0 - 2.0 * n2 / 3.0 + 5.0 * n3 / 16.0 + 41.0 * n4 / 180.0 - 127.0 * n5 / 288.0
            + 7891.0 * n6 / 37800.0,
        13.0 * n2 / 48.0 - 3.0 * n3 / 5.0 + 557.0 * n4 / 1440.0 + 281.0 * n5 / 630.0
            - 1_983_433.0 * n6 / 1_935_360.0,
        61.0 * n3 / 240.0 - 103.0 * n4 / 140.0
            + 15061.0 * n5 / 26880.0
            + 167_603.0 * n6 / 181_440.0,
        49561.0 * n4 / 161_280.0 - 179.0 * n5 / 168.0 + 6_601_661.0 * n6 / 7_257_600.0,
        34729.0 * n5 / 80640.0 - 3_418_889.0 * n6 / 1_995_840.0,
        212_378_941.0 * n6 / 319_334_400.0,
    ];
    let beta = [
        n / 2.0 - 2.0 * n2 / 3.0 + 37.0 * n3 / 96.0 - n4 / 360.0 - 81.0 * n5 / 512.0
            + 96199.0 * n6 / 604_800.0,
        n2 / 48.0 + n3 / 15.0 - 437.0 * n4 / 1440.0 + 46.0 * n5 / 105.0
            - 1_118_711.0 * n6 / 3_870_720.0,
        17.0 * n3 / 480.0 - 37.0 * n4 / 840.0 - 209.0 * n5 / 4480.0 + 5569.0 * n6 / 90720.0,
        4397.0 * n4 / 161_280.0 - 11.0 * n5 / 504.0 - 830_251.0 * n6 / 7_257_600.0,
        4583.0 * n5 / 161_280.0 - 108_847.0 * n6 / 3_991_680.0,
        20_648_693.0 * n6 / 638_668_800.0,
    ];
    Series {
        e: (F * (2.0 - F)).sqrt(),
        rectifying_radius,
        alpha,
        beta,
    }
}

/// A transverse Mercator grid on GRS80: UTM-K here, the Korea 2000 belts in [`crate::crs`].
pub(crate) struct Projection {
    lon0_deg: f64,
    false_easting: f64,
    false_northing: f64,
    /// `k0` times the rectifying radius.
    k0_a: f64,
    /// Northing of the latitude of origin, before the false northing.
    y0: f64,
}

impl Projection {
    pub(crate) fn new(
        lat0_deg: f64,
        lon0_deg: f64,
        k0: f64,
        false_easting: f64,
        false_northing: f64,
    ) -> Projection {
        let s = &*SERIES;
        let k0_a = k0 * s.rectifying_radius;
        let (xi0, _) = forward_xi_eta(s.e, &s.alpha, lat0_deg.to_radians(), 0.0);
        Projection {
            lon0_deg,
            false_easting,
            false_northing,
            k0_a,
            y0: k0_a * xi0,
        }
    }

    /// Easting and northing of `p`.
    pub(crate) fn forward(&self, p: LonLat) -> (f64, f64) {
        let s = &*SERIES;
        let (xi, eta) = forward_xi_eta(
            s.e,
            &s.alpha,
            p.lat.to_radians(),
            (p.lon - self.lon0_deg).to_radians(),
        );
        (
            self.false_easting + self.k0_a * eta,
            self.false_northing + self.k0_a * xi - self.y0,
        )
    }

    pub(crate) fn inverse(&self, x: f64, y: f64) -> LonLat {
        let s = &*SERIES;
        let xi = (y - self.false_northing + self.y0) / self.k0_a;
        let eta = (x - self.false_easting) / self.k0_a;
        let mut xi_p = xi;
        let mut eta_p = eta;
        for (j, b) in s.beta.iter().enumerate() {
            let k = 2.0 * (j as f64 + 1.0);
            xi_p -= b * (k * xi).sin() * (k * eta).cosh();
            eta_p -= b * (k * xi).cos() * (k * eta).sinh();
        }
        let tau_p = xi_p.sin() / eta_p.sinh().hypot(xi_p.cos());
        let dlon = eta_p.sinh().atan2(xi_p.cos());
        LonLat {
            lon: self.lon0_deg + dlon.to_degrees(),
            lat: tau_from_conformal(s.e, tau_p).atan().to_degrees(),
        }
    }
}

static UTMK: LazyLock<Projection> =
    LazyLock::new(|| Projection::new(LAT0_DEG, LON0_DEG, K0, FALSE_EASTING, FALSE_NORTHING));

/// tau' (tangent of the conformal latitude) from tau (tangent of the latitude).
fn conformal_tau(e: f64, tau: f64) -> f64 {
    let sigma = (e * (e * tau / tau.hypot(1.0)).atanh()).sinh();
    tau * sigma.hypot(1.0) - sigma * tau.hypot(1.0)
}

fn forward_xi_eta(e: f64, alpha: &[f64; 6], lat: f64, dlon: f64) -> (f64, f64) {
    let tau_p = conformal_tau(e, lat.tan());
    let xi_p = tau_p.atan2(dlon.cos());
    let eta_p = (dlon.sin() / tau_p.hypot(dlon.cos())).asinh();
    let mut xi = xi_p;
    let mut eta = eta_p;
    for (j, a) in alpha.iter().enumerate() {
        let k = 2.0 * (j as f64 + 1.0);
        xi += a * (k * xi_p).sin() * (k * eta_p).cosh();
        eta += a * (k * xi_p).cos() * (k * eta_p).sinh();
    }
    (xi, eta)
}

/// The EPSG:5179 area of use, "Republic of Korea (South Korea) - onshore and offshore", as west,
/// south, east and north degrees.
pub const AREA_OF_USE: [f64; 4] = [122.71, 28.6, 134.28, 40.27];
/// How far past [`AREA_OF_USE`] a point may lie, in degrees.
pub const AREA_MARGIN_DEG: f64 = 0.5;
/// Grid metres differ from ground metres by the point scale `k`. Within this of 1 a 5 m fence band
/// is off by at most 9.5 mm, inside the 1 cm the fence judgments allow.
pub const MAX_SCALE_ERROR: f64 = 0.0019;

/// Whether UTM-K judges `p` to the centimetre: inside [`AREA_OF_USE`] widened by
/// [`AREA_MARGIN_DEG`], where the grid scale is within [`MAX_SCALE_ERROR`] of 1. The scale bound is
/// the tighter one east and west, about 4 degrees of arc either side of 127.5E.
pub fn in_area(p: LonLat) -> bool {
    let [west, south, east, north] = AREA_OF_USE;
    let m = AREA_MARGIN_DEG;
    (west - m..=east + m).contains(&p.lon)
        && (south - m..=north + m).contains(&p.lat)
        && (point_scale(p) - 1.0).abs() <= MAX_SCALE_ERROR
}

/// The transverse Mercator point scale to fourth order in the arc from the central meridian
/// (Snyder 1987, eq. 8-11). Its error inside the box is below 1e-8.
pub fn point_scale(p: LonLat) -> f64 {
    let lat = p.lat.to_radians();
    let ep2 = F * (2.0 - F) / (1.0 - F).powi(2);
    let eta2 = ep2 * lat.cos().powi(2);
    let t2 = lat.tan().powi(2);
    let l2 = ((p.lon - LON0_DEG).to_radians() * lat.cos()).powi(2);
    K0 * (1.0 + (1.0 + eta2) * l2 / 2.0 + (5.0 - 4.0 * t2 + 42.0 * eta2) * l2 * l2 / 24.0)
}

/// [`to_utmk`] for a point [`in_area`], `None` for any other.
pub fn to_utmk_in_area(p: LonLat) -> Option<Utmk> {
    in_area(p).then(|| to_utmk(p))
}

/// Valid only for a point [`in_area`]; far from it the series loses accuracy and, a quarter turn
/// from the central meridian, diverges.
pub fn to_utmk(p: LonLat) -> Utmk {
    let (x, y) = UTMK.forward(p);
    Utmk { x, y }
}

pub fn from_utmk(p: Utmk) -> LonLat {
    UTMK.inverse(p.x, p.y)
}

/// Newton's method on tau, as Karney's eq. (19) to (21). Converges in two or three steps.
fn tau_from_conformal(e: f64, tau_p: f64) -> f64 {
    let e2m = 1.0 - e * e;
    let mut tau = tau_p;
    for _ in 0..8 {
        let tau_i = conformal_tau(e, tau);
        let step =
            (tau_p - tau_i) / tau_i.hypot(1.0) * (1.0 + e2m * tau * tau) / (e2m * tau.hypot(1.0));
        tau += step;
        if step.abs() <= 1e-15 * tau.abs().max(1.0) {
            break;
        }
    }
    tau
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_false_origin_maps_to_the_false_easting_and_northing() {
        let origin = to_utmk(LonLat {
            lon: LON0_DEG,
            lat: LAT0_DEG,
        });
        assert!((origin.x - FALSE_EASTING).abs() < 1e-9);
        assert!((origin.y - FALSE_NORTHING).abs() < 1e-9);
    }

    #[test]
    fn a_round_trip_stays_within_a_micrometre() {
        for (lon, lat) in [
            (124.5, 33.0),
            (131.9, 38.7),
            (126.978, 37.5665),
            (129.0, 35.1),
        ] {
            let back = from_utmk(to_utmk(LonLat { lon, lat }));
            assert!((back.lon - lon).abs() < 1e-11, "{lon} {lat}");
            assert!((back.lat - lat).abs() < 1e-11, "{lon} {lat}");
        }
    }

    #[test]
    fn the_area_holds_korea_and_stops_where_the_scale_drifts() {
        for (lon, lat) in [
            (126.978, 37.5665),
            (124.63, 37.97),
            (131.87, 37.24),
            (126.27, 33.12),
            (125.0, 40.5),
        ] {
            assert!(in_area(LonLat { lon, lat }), "{lon} {lat}");
        }
        for (lon, lat) in [
            (134.28, 28.6),
            (122.4, 30.0),
            (55.27, 25.2),
            (-0.13, 51.5),
            (36.82, -1.29),
            (37.5, 0.0),
            (127.5, 41.0),
            (f64::NAN, 37.0),
        ] {
            assert!(!in_area(LonLat { lon, lat }), "{lon} {lat}");
        }
    }
}
