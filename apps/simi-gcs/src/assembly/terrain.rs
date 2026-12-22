//! Terrain elevation: GLO-30 tiles kept in `var/terrain/glo30`, fetched over HTTPS when the map
//! settings' `terrain.online_fallback` is on, under the terrain of world packages imported into
//! `var/world-packages`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{Request, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyper_util::client::legacy::connect::HttpConnector;
use ops_mission::terrain::{
    Download, Elevation, Glo30Remote, MAX_GRID_SPAN_DEG, Terrain, TerrainConfig, TerrainSource,
    UnknownElevation,
};
use ops_mission::world_import::{WorldPackages, WorldPackagesConfig};
use ops_records::clearance::{
    Ground, GroundGrid, GroundSource, SortieTerrain, TerrainTooLarge, TrackBox,
};
use simi_geo::LonLat;
use simi_geo::raster::Bounds;
use simi_http::{BoxFuture, Routes};
use simi_store::Store;
use tokio::io::AsyncWriteExt;

use crate::assembly::platform::settings::{SectionSettings, Settings, SettingsSection};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A tile is about 50 MB, so a slow field link gets ten minutes before the fetch is dropped.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// GLO-30 tiles are under 100 MB; more is not a tile.
const MAX_TILE_BYTES: u64 = 256 << 20;

type Client =
    hyper_util::client::legacy::Client<hyper_rustls::HttpsConnector<HttpConnector>, Empty<Bytes>>;

pub struct Glo30Https {
    base: String,
    http: Client,
    settings: Settings,
}

impl Glo30Https {
    /// `base` is [`ops_mission::terrain::GLO30_BASE_URL`] outside tests.
    pub fn new(settings: Settings, base: &str) -> Glo30Https {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        connector.enforce_http(false);
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_native_roots()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "no OS root certificates; GLO-30 fetches will fail");
                hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(
                    rustls::ClientConfig::builder()
                        .with_root_certificates(rustls::RootCertStore::empty())
                        .with_no_client_auth(),
                )
            })
            .https_or_http()
            .enable_http1()
            .wrap_connector(connector);
        Glo30Https {
            base: base.trim_end_matches('/').to_owned(),
            http: hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(https),
            settings,
        }
    }

    async fn fetch(&self, name: &str, dest: &Path) -> Result<Download, String> {
        let url = format!("{}/{name}/{name}.tif", self.base);
        let request = Request::get(url)
            .body(Empty::new())
            .map_err(|error| error.to_string())?;
        let response = self
            .http
            .request(request)
            .await
            .map_err(|error| error.to_string())?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(Download::NotFound),
            status => return Err(format!("HTTP {status}")),
        }
        let mut body = response.into_body();
        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|error| error.to_string())?;
        let mut written = 0u64;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|error| error.to_string())?;
            if let Ok(data) = frame.into_data() {
                written += data.len() as u64;
                if written > MAX_TILE_BYTES {
                    return Err(format!("more than {MAX_TILE_BYTES} bytes"));
                }
                file.write_all(&data)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        file.sync_all().await.map_err(|error| error.to_string())?;
        Ok(Download::Saved)
    }
}

impl Glo30Remote for Glo30Https {
    fn enabled(&self) -> BoxFuture<'_, bool> {
        Box::pin(async {
            match self.settings.read(SettingsSection::Map).await {
                Ok(view) => match view.settings {
                    SectionSettings::Map(map) => map.terrain.online_fallback,
                    _ => unreachable!("the map section reads as map settings"),
                },
                Err(error) => {
                    tracing::warn!(?error, "map settings unreadable; no GLO-30 fetch");
                    false
                }
            }
        })
    }

    fn download<'a>(
        &'a self,
        name: &'a str,
        dest: &'a Path,
    ) -> BoxFuture<'a, Result<Download, String>> {
        Box::pin(async move {
            tokio::time::timeout(DOWNLOAD_TIMEOUT, self.fetch(name, dest))
                .await
                .unwrap_or_else(|_| Err("timed out".to_owned()))
        })
    }
}

/// The terrain service over `var/terrain/glo30`.
pub fn terrain(var: &Path, remote: Glo30Https) -> Terrain {
    let dir: PathBuf = var.join("terrain").join("glo30");
    Terrain::new(TerrainConfig::glo30(dir), Arc::new(remote))
}

pub fn routes(terrain: &Terrain) -> Routes {
    ops_mission::terrain::http::routes(terrain.clone())
}

/// The packages kept in `var/world-packages`, whose terrain `terrain` reads first. `store` must
/// have `ops_mission::MIGRATIONS` applied.
pub async fn world_packages(
    store: Store,
    var: &Path,
    terrain: &Terrain,
) -> Result<WorldPackages, String> {
    WorldPackages::open(
        store,
        WorldPackagesConfig::new(var.join("world-packages")),
        terrain.clone(),
    )
    .await
    .map_err(|error| format!("world packages could not be opened: {error:?}"))
}

pub fn world_package_routes(packages: &WorldPackages) -> Routes {
    ops_mission::world_import_http::routes(packages.clone())
}

/// The terrain a sortie's clearance reads (spec REC-09): imported world packages first, then
/// GLO-30, the same service planning reads.
pub struct SortieGround {
    pub terrain: Terrain,
    pub packages: WorldPackages,
}

fn ground_source(source: TerrainSource) -> GroundSource {
    let info = source.info();
    GroundSource {
        id: match source {
            TerrainSource::WorldPackageDsm => "world_package_dsm",
            TerrainSource::WorldPackageDtm => "world_package_dtm",
            TerrainSource::CopernicusGlo30 => "copernicus_glo30",
        }
        .to_owned(),
        name: info.name.to_owned(),
        resolution_m: info.resolution_m,
        attribution: info.attribution.to_owned(),
    }
}

/// An offline tile and a tile the fallback setting keeps off may both answer later without the
/// sources changing, so neither is kept.
fn grounds(elevations: Vec<Elevation>) -> Vec<Ground> {
    let mut sources: Vec<(TerrainSource, Arc<GroundSource>)> = Vec::new();
    elevations
        .into_iter()
        .map(|elevation| match elevation {
            Elevation::Known { amsl_m, source } => {
                let shared = match sources.iter().find(|(id, _)| *id == source) {
                    Some((_, shared)) => Arc::clone(shared),
                    None => {
                        let shared = Arc::new(ground_source(source));
                        sources.push((source, Arc::clone(&shared)));
                        shared
                    }
                };
                Ground::Known {
                    amsl_m,
                    source: shared,
                }
            }
            Elevation::Unknown { reason } => match reason {
                UnknownElevation::Void | UnknownElevation::NoCoverage => Ground::Missing,
                UnknownElevation::Offline | UnknownElevation::FallbackOff => Ground::Offline,
                UnknownElevation::Unreadable => Ground::Unreadable,
            },
        })
        .collect()
}

fn lon_lat(points: &[(f64, f64)]) -> Vec<LonLat> {
    points
        .iter()
        .map(|&(lat, lon)| LonLat { lon, lat })
        .collect()
}

impl SortieTerrain for SortieGround {
    fn sources_key(&self) -> BoxFuture<'_, String> {
        Box::pin(async move {
            match self.packages.list().await {
                Ok(list) => list
                    .packages
                    .iter()
                    .map(|package| package.id.as_str())
                    .chain(std::iter::once("glo30"))
                    .collect::<Vec<_>>()
                    .join("+"),
                Err(error) => {
                    tracing::warn!(?error, "world packages could not be listed");
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    format!("unlisted-{}", now.as_nanos())
                }
            }
        })
    }

    fn surface(
        &self,
        points: Vec<(f64, f64)>,
    ) -> BoxFuture<'_, Result<Vec<Ground>, TerrainTooLarge>> {
        Box::pin(async move {
            let elevations = self
                .terrain
                .elevations(&lon_lat(&points))
                .await
                .map_err(|_| TerrainTooLarge)?;
            Ok(grounds(elevations))
        })
    }

    fn standing(&self, point: (f64, f64)) -> BoxFuture<'_, Result<Ground, TerrainTooLarge>> {
        Box::pin(async move {
            let elevations = self
                .terrain
                .standing_ground(&lon_lat(&[point]))
                .await
                .map_err(|_| TerrainTooLarge)?;
            Ok(grounds(elevations).pop().unwrap_or(Ground::Missing))
        })
    }

    fn grid(
        &self,
        bounds: TrackBox,
        cells: u32,
    ) -> BoxFuture<'_, Result<GroundGrid, TerrainTooLarge>> {
        Box::pin(async move {
            if bounds.north - bounds.south > MAX_GRID_SPAN_DEG
                || bounds.east - bounds.west > MAX_GRID_SPAN_DEG
            {
                return Err(TerrainTooLarge);
            }
            let heights = self
                .terrain
                .grid(
                    Bounds {
                        south: bounds.south,
                        west: bounds.west,
                        north: bounds.north,
                        east: bounds.east,
                    },
                    cells,
                )
                .await
                .map_err(|_| TerrainTooLarge)?;
            let grid = heights.grid;
            Ok(GroundGrid {
                bounds: TrackBox {
                    west: grid.bounds.west,
                    south: grid.bounds.south,
                    east: grid.bounds.east,
                    north: grid.bounds.north,
                },
                cols: grid.cols,
                rows: grid.rows,
                heights: grounds(heights.elevations),
            })
        })
    }
}

pub fn follow_routes(terrain: &Terrain) -> Routes {
    ops_mission::terrain_follow::routes(terrain.clone())
}

pub fn world_capture_routes(
    terrain: &Terrain,
    buildings: Arc<dyn ops_mission::buildings::BuildingData>,
    limit: Arc<dyn ops_api::AltitudeLimit>,
) -> Routes {
    ops_mission::survey::world_capture::routes(ops_mission::survey::world_capture::CaptureWorld {
        terrain: terrain.clone(),
        buildings,
        limit,
    })
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::Router;
    use axum::routing::get;
    use simi_store::Store;

    use super::*;

    async fn settings() -> (tempfile::TempDir, Settings) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[crate::assembly::platform::settings::MIGRATIONS])
            .await
            .unwrap();
        (dir, Settings::new(store))
    }

    async fn serve(router: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        addr
    }

    #[tokio::test]
    async fn downloads_a_tile_reports_sea_and_fails_on_errors() {
        let (dir, settings) = settings().await;
        let tile = "Copernicus_DSM_COG_10_N37_00_E127_00_DEM";
        let addr = serve(
            Router::new()
                .route(
                    &format!("/{tile}/{tile}.tif"),
                    get(|| async { b"tile bytes".to_vec() }),
                )
                .route(
                    "/broken/broken.tif",
                    get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
                ),
        )
        .await;
        let remote = Glo30Https::new(settings, &format!("http://{addr}/"));
        assert!(remote.enabled().await, "the fallback is on by default");
        let dest = dir.path().join("tile.part");
        assert_eq!(remote.download(tile, &dest).await, Ok(Download::Saved));
        assert_eq!(std::fs::read(&dest).unwrap(), b"tile bytes");
        assert_eq!(
            remote
                .download("Copernicus_DSM_COG_10_N34_00_E124_00_DEM", &dest)
                .await,
            Ok(Download::NotFound)
        );
        assert!(remote.download("broken", &dest).await.is_err());

        // A refused connection is an error at once, not a hang.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let (_dir, settings) = self::settings().await;
        let offline = Glo30Https::new(settings, &format!("http://127.0.0.1:{port}"));
        let started = std::time::Instant::now();
        assert!(offline.download(tile, &dest).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
