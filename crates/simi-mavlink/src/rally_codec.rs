//! Rally points as mission items of `MAV_MISSION_TYPE_RALLY`.

/// One rally point: WGS84 degrees and metres above home.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RallyItem {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_m: f64,
}
