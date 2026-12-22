use simi_geo::LonLat;

/// The ground under the capture: G4-05 terrain on the GCS, the reconstruction's DTM in Studio.
pub trait GroundModel {
    /// Height above the WGS84 ellipsoid, metres, or `None` where the model has no data.
    fn height_ellipsoid_m(&self, at: LonLat) -> Option<f64>;
}
