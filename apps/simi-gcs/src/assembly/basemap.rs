//! Background map tiles in `var/basemap.mbtiles`, fetched with the map key from
//! `var/gcs-secrets.json`.

use std::path::Path;

use ops_mission::basemap::{BASEMAP_FILE, Basemap};
use simi_http::Routes;
use simi_store::StoreError;

use crate::assembly::platform::settings::Settings;
use crate::assembly::platform::vworld::{VWORLD_BASE, Vworld};

/// `var` is the GCS `root`'s data folder.
pub async fn open(
    root: &Path,
    var: &Path,
    vworld: Vworld,
    settings: Settings,
) -> Result<Basemap, StoreError> {
    Basemap::open(
        &var.join(BASEMAP_FILE),
        root,
        super::spatial::host(vworld, settings),
        VWORLD_BASE,
    )
    .await
}

pub fn routes(basemap: &Basemap) -> Routes {
    ops_mission::basemap::http::routes(basemap.clone())
}
