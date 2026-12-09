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
use ops_mission::terrain::{Download, Glo30Remote, Terrain, TerrainConfig};
use ops_mission::world_import::{DEFAULT_MAX_UPLOAD_BYTES, WorldPackages, WorldPackagesConfig};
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
        WorldPackagesConfig {
            dir: var.join("world-packages"),
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
        },
        terrain.clone(),
    )
    .await
    .map_err(|error| format!("world packages could not be opened: {error:?}"))
}

pub fn world_package_routes(packages: &WorldPackages) -> Routes {
    ops_mission::world_import_http::routes(packages.clone())
}

pub fn follow_routes(terrain: &Terrain) -> Routes {
    ops_mission::terrain_follow::routes(terrain.clone())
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
