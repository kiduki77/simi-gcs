//! The sun's elevation at a time and place, by the NOAA Solar Calculator formulas (Meeus,
//! Astronomical Algorithms) without atmospheric refraction.

/// Degrees above the horizon; negative after sunset. `at_us` is microseconds since the epoch.
pub fn sun_elevation_deg(at_us: i64, lat_deg: f64, lon_deg: f64) -> f64 {
    let century = (at_us as f64 / 1e6 / 86400.0 + 2440587.5 - 2451545.0) / 36525.0;
    let mean_long = ((280.46646 + century * (36000.76983 + century * 0.0003032)).rem_euclid(360.0))
        .to_radians();
    let anomaly = (357.52911 + century * (35999.05029 - 0.0001537 * century)).to_radians();
    let eccentricity = 0.016708634 - century * (0.000042037 + 0.0000001267 * century);
    let centre = anomaly.sin() * (1.914602 - century * (0.004817 + 0.000014 * century))
        + (2.0 * anomaly).sin() * (0.019993 - 0.000101 * century)
        + (3.0 * anomaly).sin() * 0.000289;
    let node = (125.04 - 1934.136 * century).to_radians();
    let apparent_long =
        (mean_long.to_degrees() + centre - 0.00569 - 0.00478 * node.sin()).to_radians();
    let mean_obliquity = 23.0
        + (26.0 + (21.448 - century * (46.815 + century * (0.00059 - century * 0.001813))) / 60.0)
            / 60.0;
    let obliquity = (mean_obliquity + 0.00256 * node.cos()).to_radians();
    let declination = (obliquity.sin() * apparent_long.sin()).asin();
    let y = (obliquity / 2.0).tan().powi(2);
    let equation_min = 4.0
        * (y * (2.0 * mean_long).sin() - 2.0 * eccentricity * anomaly.sin()
            + 4.0 * eccentricity * y * anomaly.sin() * (2.0 * mean_long).cos()
            - 0.5 * y * y * (4.0 * mean_long).sin()
            - 1.25 * eccentricity * eccentricity * (2.0 * anomaly).sin())
        .to_degrees();
    let of_day = at_us.rem_euclid(86_400_000_000);
    let (seconds, micros) = (of_day / 1_000_000, of_day % 1_000_000);
    let minutes = (seconds / 3600 * 60 + seconds % 3600 / 60) as f64
        + ((seconds % 60) as f64 + micros as f64 / 1e6) / 60.0;
    let hour_angle =
        (((minutes + equation_min + 4.0 * lon_deg).rem_euclid(1440.0)) / 4.0 - 180.0).to_radians();
    let lat = lat_deg.to_radians();
    let cosine = lat.sin() * declination.sin() + lat.cos() * declination.cos() * hour_angle.cos();
    90.0 - cosine.clamp(-1.0, 1.0).acos().to_degrees()
}
