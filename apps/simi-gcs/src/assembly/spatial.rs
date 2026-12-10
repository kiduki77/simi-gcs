//! Kept V-World layers: the map key from `var/gcs-secrets.json` and the age limit from the map
//! settings, both read when used.

use std::sync::Arc;

use ops_mission::vworld::client::ApiKey;
use ops_mission::vworld::{Spatial, SpatialHost};
use simi_http::{BoxFuture, Routes};
use simi_store::Store;

use crate::assembly::platform::settings::{
    MIN_AIRSPACE_AGE_DAYS, SectionSettings, Settings, SettingsSection,
};
use crate::assembly::platform::vworld::{VWORLD_BASE, Vworld};

struct Host {
    vworld: Vworld,
    settings: Settings,
}

impl SpatialHost for Host {
    fn key(&self) -> BoxFuture<'_, Option<ApiKey>> {
        Box::pin(async {
            self.vworld
                .key()
                .await
                .map(|key| ApiKey::new(key.expose().to_owned()))
        })
    }

    fn max_age_days(&self) -> BoxFuture<'_, u32> {
        Box::pin(async {
            match self.settings.read(SettingsSection::Map).await {
                Ok(view) => match view.settings {
                    SectionSettings::Map(map) => map.airspace.max_age_days,
                    _ => unreachable!("the map section reads as map settings"),
                },
                // The shortest limit, so unreadable settings never make old data fresh.
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        "map settings unreadable; airspace age limit is 1 day"
                    );
                    MIN_AIRSPACE_AGE_DAYS
                }
            }
        })
    }
}

/// The map key and the airspace age limit, for the spatial layers and the basemap.
pub fn host(vworld: Vworld, settings: Settings) -> Arc<dyn SpatialHost> {
    Arc::new(Host { vworld, settings })
}

pub fn spatial(store: Store, vworld: Vworld, settings: Settings) -> Spatial {
    Spatial::new(store, host(vworld, settings), VWORLD_BASE)
}

pub fn routes(spatial: &Spatial) -> Routes {
    ops_mission::vworld::http::routes(spatial.clone())
}
