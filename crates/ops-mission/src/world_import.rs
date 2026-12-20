//! World packages for mission planning (spec MIS-29). The GCS imports `Gcs` profile packages
//! (`world-api`, UWP version 1) and plans over their terrain before GLO-30's.
//!
//! **All or nothing.** Every embedded artifact must match its size and sha256, the package must
//! be a `Gcs` one, its extent a valid polygon in the UTM-K area, and every terrain layer the GCS
//! reads must be orthometric over EGM2008 (the G4-05 contract) in a GeoTIFF it can open that
//! names its void value. Terrain is read only inside the extent. If any check fails nothing is
//! kept: blobs are written to a staging folder and only renamed into `var/world-packages/<id>/`
//! once all passed.
//!
//! **What is kept.** External artifacts are only listed, with their hash and size, from the
//! manifest kept in `world_packages`. Kinds this GCS does not know, and terrain payloads in a
//! schema other than 1, are ignored: they are listed and never read. Licenses are information
//! and refuse nothing.
//!
//! **Terrain pyramids.** Each terrain layer's max pyramid is built at import, which reads every
//! post once, and kept next to its raster (see [`crate::terrain::Pyramid`]).
//!
//! **Crashes.** An upload or a staging folder is removed, off the async threads, when its
//! request or import ends or is dropped, once nothing writes to it any more. One a crash left
//! behind, a package folder with no row, and a pyramid left half written in a kept package are
//! removed when the service opens, so an import cut short leaves nothing in use.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use simi_geo::raster::GeoRaster;
use simi_geo::{LonLat, ValidPolygon};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use utoipa::ToSchema;
use world_api::manifest::GeoPoint;
use world_api::{
    Artifact, ArtifactKind, BlobSink, Crs, LayerCrs, LicenseInfo, PackageError, PackageProfile,
    Sha256, Storage, VerticalDatum, WorldRef, read_manifest,
};

use crate::terrain::{PackageLayer, Pyramid, Terrain, TerrainSurface};

/// A `Gcs` package carries terrain, obstacles, buildings, roads and ortho imagery for one site.
pub const DEFAULT_MAX_UPLOAD_BYTES: u64 = 16 << 30;
/// The terrain payload this GCS reads: a single-band GeoTIFF in EPSG:4326.
pub const TERRAIN_SCHEMA: u32 = 1;

/// An upload that sends nothing for this long is dropped.
pub const DEFAULT_UPLOAD_IDLE: Duration = Duration::from_secs(60);
/// An upload still running after this long is dropped: 16 GiB at about 1.2 MB/s.
pub const DEFAULT_UPLOAD_TOTAL: Duration = Duration::from_secs(4 * 60 * 60);

#[derive(Debug, Clone)]
pub struct WorldPackagesConfig {
    /// `var/world-packages`.
    pub dir: PathBuf,
    pub max_upload_bytes: u64,
    pub upload_idle: Duration,
    pub upload_total: Duration,
}

impl WorldPackagesConfig {
    pub fn new(dir: PathBuf) -> WorldPackagesConfig {
        WorldPackagesConfig {
            dir,
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            upload_idle: DEFAULT_UPLOAD_IDLE,
            upload_total: DEFAULT_UPLOAD_TOTAL,
        }
    }
}

/// The imported packages. Cheap to clone.
#[derive(Clone)]
pub struct WorldPackages {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    config: WorldPackagesConfig,
    terrain: Terrain,
    /// One import at a time, so two uploads of one package cannot both commit.
    importing: tokio::sync::Mutex<()>,
    /// One upload at a time, so two cannot fill the disk together.
    uploading: tokio::sync::Mutex<()>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct WorldPackageView {
    /// sha256 of the manifest's canonical JSON.
    #[schema(pattern = "^[0-9a-f]{64}$")]
    pub id: String,
    pub world: WorldRef,
    pub imported_by: String,
    /// Unix milliseconds.
    pub imported_at: i64,
    pub extent: Vec<GeoPoint>,
    /// Embedded artifacts the GCS reads, each checked against its sha256 at import.
    pub embedded: Vec<ArtifactSummary>,
    /// Artifacts not in the package, recorded by hash and size only.
    pub external: Vec<ArtifactSummary>,
    /// Artifacts of kinds or payload schemas this GCS does not read, by id.
    pub ignored: Vec<String>,
    pub licenses: Vec<LicenseInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ArtifactSummary {
    pub id: String,
    /// The kind's name in the manifest, such as `dtm` or `gaussian`.
    pub kind: String,
    pub schema: u32,
    pub sha256: Sha256,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct WorldPackageList {
    /// Newest first, the order terrain reads them in.
    pub packages: Vec<WorldPackageView>,
}

/// An embedded artifact of an imported package, on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerFile {
    pub package: String,
    pub artifact_id: String,
    pub schema: u32,
    pub crs: Option<LayerCrs>,
    pub path: PathBuf,
    /// The package's manifest extent.
    pub extent: Vec<GeoPoint>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WorldImportError {
    /// Not `multipart/form-data` with one `file` part.
    BadUpload,
    UploadTooLarge,
    /// Another upload is running.
    Busy,
    /// The disk has less room than the upload needs: its archive, its staged blobs and a margin.
    DiskSpace {
        needed_bytes: u64,
        available_bytes: u64,
    },
    /// The upload stalled or ran too long.
    UploadTimeout,
    /// The archive or its manifest breaks the format. `reason` is [`PackageError::reason`].
    Invalid {
        reason: &'static str,
        artifact_id: Option<String>,
    },
    ChecksumMismatch {
        artifact_id: String,
    },
    ProfileUnsupported {
        profile: &'static str,
    },
    TerrainDatumUnsupported {
        artifact_id: String,
        datum: Option<VerticalDatum>,
    },
    TerrainCrsUnsupported {
        artifact_id: String,
    },
    TerrainUnreadable {
        artifact_id: String,
    },
    /// A terrain raster with no GDAL nodata tag, so its fill could read as heights.
    TerrainNodataMissing {
        artifact_id: String,
    },
    UnknownPackage,
    Storage,
}

impl From<StoreError> for WorldImportError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "world package store failed");
        WorldImportError::Storage
    }
}

impl From<PackageError> for WorldImportError {
    fn from(error: PackageError) -> Self {
        match error {
            PackageError::ChecksumMismatch { artifact_id } => {
                WorldImportError::ChecksumMismatch { artifact_id }
            }
            PackageError::Sink(kind) => {
                tracing::error!(?kind, "world package blobs could not be written");
                WorldImportError::Storage
            }
            PackageError::SizeMismatch { ref artifact_id }
            | PackageError::MissingBlob { ref artifact_id } => WorldImportError::Invalid {
                reason: error.reason(),
                artifact_id: Some(artifact_id.clone()),
            },
            other => WorldImportError::Invalid {
                reason: other.reason(),
                artifact_id: None,
            },
        }
    }
}

/// What a package gives the GCS, once its checks passed.
#[derive(Debug, Clone, PartialEq)]
struct Accepted {
    /// Readable terrain layers, DSM before DTM.
    terrain: Vec<(Sha256, TerrainSurface)>,
    ignored: Vec<String>,
}

/// The GCS's own rules, over a manifest whose blobs matched.
fn accept(artifacts: &[Artifact], profile: &PackageProfile) -> Result<Accepted, WorldImportError> {
    match profile {
        PackageProfile::Gcs => {}
        PackageProfile::Full => {
            return Err(WorldImportError::ProfileUnsupported { profile: "full" });
        }
        PackageProfile::Engine { .. } => {
            return Err(WorldImportError::ProfileUnsupported { profile: "engine" });
        }
    }
    let mut terrain = Vec::new();
    for artifact in artifacts {
        let surface = match artifact.kind {
            ArtifactKind::Dsm => TerrainSurface::Dsm,
            ArtifactKind::Dtm => TerrainSurface::Dtm,
            _ => continue,
        };
        if artifact.storage == Storage::External || artifact.schema != TERRAIN_SCHEMA {
            continue;
        }
        let crs = artifact.crs;
        if crs.map(|crs| crs.vertical) != Some(VerticalDatum::Egm2008) {
            return Err(WorldImportError::TerrainDatumUnsupported {
                artifact_id: artifact.id.clone(),
                datum: crs.map(|crs| crs.vertical),
            });
        }
        if crs.map(|crs| crs.horizontal) != Some(Crs::WGS84) {
            return Err(WorldImportError::TerrainCrsUnsupported {
                artifact_id: artifact.id.clone(),
            });
        }
        terrain.push((artifact.sha256, surface));
    }
    terrain.sort_by_key(|&(_, surface)| surface == TerrainSurface::Dtm);
    Ok(Accepted {
        terrain,
        ignored: ignored(artifacts),
    })
}

fn ignored(artifacts: &[Artifact]) -> Vec<String> {
    artifacts
        .iter()
        .filter(|artifact| {
            artifact.kind == ArtifactKind::Unknown
                || (matches!(artifact.kind, ArtifactKind::Dtm | ArtifactKind::Dsm)
                    && artifact.schema != TERRAIN_SCHEMA)
        })
        .map(|artifact| artifact.id.clone())
        .collect()
}

/// Writes each blob to `dir/<sha256>`.
struct Staging {
    dir: PathBuf,
}

impl BlobSink for Staging {
    fn put(&mut self, sha256: &Sha256, blob: &mut dyn Read) -> io::Result<()> {
        let mut file = BufWriter::new(File::create(self.dir.join(sha256.to_string()))?);
        io::copy(blob, &mut file)?;
        file.into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()
    }
}

/// A file or folder that is removed when this is dropped, off the async threads.
pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Removes it now, off the async threads.
    pub(crate) async fn remove(mut self) {
        let leftover = Leftover(std::mem::take(&mut self.0));
        // A failed join means the task panicked or the runtime is shutting down; either way the
        // leftover was dropped, and so removed, already.
        let _ = tokio::task::spawn_blocking(move || drop(leftover)).await;
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.0.as_os_str().is_empty() {
            return;
        }
        let leftover = Leftover(std::mem::take(&mut self.0));
        match tokio::runtime::Handle::try_current() {
            // A runtime shutting down drops the task unrun, which removes the leftover here.
            Ok(runtime) => drop(runtime.spawn_blocking(move || drop(leftover))),
            Err(_) => drop(leftover),
        }
    }
}

/// Removes its file or folder, blocking, when dropped.
struct Leftover(PathBuf);

impl Drop for Leftover {
    fn drop(&mut self) {
        let removed = if self.0.is_dir() {
            std::fs::remove_dir_all(&self.0)
        } else {
            std::fs::remove_file(&self.0)
        };
        match removed {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %self.0.display(), %error, "world package leftover not removed yet");
            }
        }
    }
}

fn fresh_name(prefix: &str) -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source works");
    format!("{prefix}{}", hex::encode(bytes))
}

fn is_package_id(text: &str) -> bool {
    text.parse::<Sha256>().is_ok()
}

impl WorldPackages {
    /// The store must have [`crate::MIGRATIONS`] applied. Removes what an interrupted import
    /// left in `config.dir` and gives `terrain` the kept packages' layers.
    pub async fn open(
        store: Store,
        config: WorldPackagesConfig,
        terrain: Terrain,
    ) -> Result<WorldPackages, WorldImportError> {
        let packages = WorldPackages {
            inner: Arc::new(Inner {
                store,
                config,
                terrain,
                importing: tokio::sync::Mutex::new(()),
                uploading: tokio::sync::Mutex::new(()),
            }),
        };
        tokio::fs::create_dir_all(&packages.inner.config.dir)
            .await
            .map_err(|_| WorldImportError::Storage)?;
        let kept: BTreeSet<String> = packages
            .rows()
            .await?
            .into_iter()
            .map(|row| row.id)
            .collect();
        let dir = packages.inner.config.dir.clone();
        tokio::task::spawn_blocking(move || sweep(&dir, &kept))
            .await
            .map_err(|_| WorldImportError::Storage)?;
        packages.reload_terrain().await?;
        Ok(packages)
    }

    pub fn config(&self) -> &WorldPackagesConfig {
        &self.inner.config
    }

    /// The right to receive an upload, held until it is imported or refused.
    pub fn try_upload(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, WorldImportError> {
        self.inner
            .uploading
            .try_lock()
            .map_err(|_| WorldImportError::Busy)
    }

    /// A new path for an upload to stream to, removed with [`Scratch::remove`] or when dropped,
    /// or by [`WorldPackages::open`] if the process stops first.
    pub(crate) fn incoming(&self) -> Scratch {
        Scratch(self.inner.config.dir.join(fresh_name(".incoming-")))
    }

    /// Imports the `.simiworld` file at `archive`, which the caller removes afterwards. `true`
    /// when the package is new; importing a kept package again changes nothing.
    pub async fn import(
        &self,
        archive: &Path,
        imported_by: String,
    ) -> Result<(WorldPackageView, bool), WorldImportError> {
        let _importing = self.inner.importing.lock().await;
        let staging = Scratch(self.inner.config.dir.join(fresh_name(".staging-")));
        let archive = archive.to_owned();
        // The blocking task holds the staging folder until it returns, so an import dropped
        // meanwhile removes the folder once nothing writes to it.
        let (staging, checked) = tokio::task::spawn_blocking(move || {
            let checked = stage(&archive, staging.path());
            (staging, checked)
        })
        .await
        .map_err(|_| WorldImportError::Storage)?;
        let kept = match checked {
            Ok((package, accepted)) => {
                self.keep(staging.path(), package, accepted, imported_by)
                    .await
            }
            Err(error) => Err(error),
        };
        staging.remove().await;
        kept
    }

    /// Keeps the package checked into `staging`, unless it is kept already.
    async fn keep(
        &self,
        staging: &Path,
        package: world_api::VerifiedPackage,
        accepted: Accepted,
        imported_by: String,
    ) -> Result<(WorldPackageView, bool), WorldImportError> {
        let id = package.id.to_string();
        if let Some(row) = self.rows().await?.into_iter().find(|row| row.id == id) {
            return Ok((row.view(), false));
        }
        let Ok(manifest) = String::from_utf8(package.manifest_json) else {
            return Err(WorldImportError::Invalid {
                reason: "manifest_not_json",
                artifact_id: None,
            });
        };
        let target = self.inner.config.dir.join(&id);
        remove_dir(&target).await;
        if tokio::fs::rename(staging, &target).await.is_err() {
            return Err(WorldImportError::Storage);
        }
        let row = Row {
            id,
            manifest: package.manifest,
            manifest_json: manifest,
            imported_by,
            imported_at: crate::library::now_ms(),
        };
        let insert = row.clone();
        let written = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO world_packages
                     (id, world_id, world_version, manifest, imported_by, imported_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        insert.id,
                        insert.manifest.world.world_id,
                        insert.manifest.world.version,
                        insert.manifest_json,
                        insert.imported_by,
                        insert.imported_at
                    ],
                )?;
                Ok::<_, StoreError>(())
            })
            .await;
        if let Err(error) = written {
            remove_dir(&target).await;
            return Err(error.into());
        }
        tracing::info!(id = %row.id, terrain = accepted.terrain.len(), "world package imported");
        self.reload_terrain().await?;
        Ok((row.view(), true))
    }

    pub async fn list(&self) -> Result<WorldPackageList, WorldImportError> {
        Ok(WorldPackageList {
            packages: self.rows().await?.iter().map(Row::view).collect(),
        })
    }

    /// Forgets a package. Terrain stops reading it at once; its folder goes now, or at the next
    /// start if a read still holds a file open.
    pub async fn delete(&self, id: &str) -> Result<(), WorldImportError> {
        if !is_package_id(id) {
            return Err(WorldImportError::UnknownPackage);
        }
        let _importing = self.inner.importing.lock().await;
        let key = id.to_owned();
        let deleted = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                Ok::<_, StoreError>(
                    tx.execute("DELETE FROM world_packages WHERE id = ?1", [key])? == 1,
                )
            })
            .await?;
        if !deleted {
            return Err(WorldImportError::UnknownPackage);
        }
        self.reload_terrain().await?;
        remove_dir(&self.inner.config.dir.join(id)).await;
        Ok(())
    }

    /// Embedded artifacts of one kind, newest package first. Road avoidance (G4-04) reads roads
    /// here before V-World's.
    pub async fn layer_files(
        &self,
        kind: &ArtifactKind,
    ) -> Result<Vec<LayerFile>, WorldImportError> {
        let dir = &self.inner.config.dir;
        Ok(self
            .rows()
            .await?
            .into_iter()
            .flat_map(|row| {
                let package_dir = dir.join(&row.id);
                row.manifest
                    .artifacts
                    .into_iter()
                    .filter(|artifact| {
                        artifact.kind == *kind
                            && matches!(artifact.storage, Storage::Embedded { .. })
                    })
                    .map(move |artifact| LayerFile {
                        package: row.id.clone(),
                        path: package_dir.join(artifact.sha256.to_string()),
                        artifact_id: artifact.id,
                        schema: artifact.schema,
                        crs: artifact.crs,
                        extent: row.manifest.extent.clone(),
                    })
            })
            .collect())
    }

    /// Newest first.
    async fn rows(&self) -> Result<Vec<Row>, WorldImportError> {
        let raw: Vec<(String, String, String, i64)> = self
            .inner
            .store
            .read(|conn| {
                conn.prepare(
                    "SELECT id, manifest, imported_by, imported_at FROM world_packages
                     ORDER BY imported_at DESC, id",
                )?
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<Result<_, _>>()
                .map_err(StoreError::from)
            })
            .await?;
        raw.into_iter()
            .map(|(id, manifest_json, imported_by, imported_at)| {
                let (_, manifest) = read_manifest(manifest_json.as_bytes()).map_err(|error| {
                    tracing::error!(%id, %error, "kept world package manifest unreadable");
                    WorldImportError::Storage
                })?;
                Ok(Row {
                    id,
                    manifest,
                    manifest_json,
                    imported_by,
                    imported_at,
                })
            })
            .collect()
    }

    async fn reload_terrain(&self) -> Result<(), WorldImportError> {
        let rows = self.rows().await?;
        let dir = self.inner.config.dir.clone();
        let layers = tokio::task::spawn_blocking(move || terrain_layers(&dir, &rows))
            .await
            .map_err(|_| WorldImportError::Storage)?;
        self.inner.terrain.use_packages(layers);
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Row {
    id: String,
    manifest: world_api::WorldPackageManifest,
    manifest_json: String,
    imported_by: String,
    imported_at: i64,
}

impl Row {
    fn view(&self) -> WorldPackageView {
        let ignored = ignored(&self.manifest.artifacts);
        let summary = |artifact: &Artifact| ArtifactSummary {
            id: artifact.id.clone(),
            kind: artifact.kind.name().to_owned(),
            schema: artifact.schema,
            sha256: artifact.sha256,
            size: artifact.size,
        };
        let (external, embedded): (Vec<&Artifact>, Vec<&Artifact>) = self
            .manifest
            .artifacts
            .iter()
            .filter(|artifact| !ignored.contains(&artifact.id))
            .partition(|artifact| artifact.storage == Storage::External);
        WorldPackageView {
            id: self.id.clone(),
            world: self.manifest.world.clone(),
            imported_by: self.imported_by.clone(),
            imported_at: self.imported_at,
            extent: self.manifest.extent.clone(),
            embedded: embedded.into_iter().map(summary).collect(),
            external: external.into_iter().map(summary).collect(),
            ignored,
            licenses: self.manifest.licenses.clone(),
        }
    }
}

/// Verifies `archive` into `staging` and applies the GCS's rules, opening every terrain layer.
fn stage(
    archive: &Path,
    staging: &Path,
) -> Result<(world_api::VerifiedPackage, Accepted), WorldImportError> {
    std::fs::create_dir_all(staging).map_err(|_| WorldImportError::Storage)?;
    let file = File::open(archive).map_err(|_| WorldImportError::Storage)?;
    let package = world_api::verify(
        BufReader::new(file),
        &mut Staging {
            dir: staging.to_owned(),
        },
    )?;
    let accepted = accept(&package.manifest.artifacts, &package.manifest.profile)?;
    let Some(extent) = extent_polygon(&package.manifest.extent) else {
        return Err(WorldImportError::Invalid {
            reason: "extent_invalid",
            artifact_id: None,
        });
    };
    for (sha256, _) in &accepted.terrain {
        let artifact_id = || {
            package
                .manifest
                .artifacts
                .iter()
                .find(|artifact| artifact.sha256 == *sha256)
                .map(|artifact| artifact.id.clone())
                .unwrap_or_default()
        };
        let path = staging.join(sha256.to_string());
        let opened = GeoRaster::open(&path).and_then(|raster| {
            if raster.nodata().is_some() {
                Pyramid::load_or_build(&path, &raster, sha256, &extent).map(Some)
            } else {
                Ok(None)
            }
        });
        match opened {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(WorldImportError::TerrainNodataMissing {
                    artifact_id: artifact_id(),
                });
            }
            Err(error) => {
                let artifact_id = artifact_id();
                tracing::info!(%artifact_id, %error, "world package terrain refused");
                return Err(WorldImportError::TerrainUnreadable { artifact_id });
            }
        }
    }
    Ok((package, accepted))
}

/// The manifest's extent ring, which may or may not repeat its first point at the end.
pub(crate) fn extent_polygon(extent: &[GeoPoint]) -> Option<ValidPolygon> {
    let mut ring: Vec<LonLat> = extent
        .iter()
        .map(|point| LonLat {
            lon: point.lon,
            lat: point.lat,
        })
        .collect();
    if ring.len() > 1 && ring.first() == ring.last() {
        ring.pop();
    }
    ValidPolygon::from_ring(ring).ok()
}

fn terrain_layers(dir: &Path, rows: &[Row]) -> Vec<PackageLayer> {
    let mut layers = Vec::new();
    for row in rows {
        let (Ok(accepted), Some(extent)) = (
            accept(&row.manifest.artifacts, &row.manifest.profile),
            extent_polygon(&row.manifest.extent),
        ) else {
            tracing::error!(id = %row.id, "kept world package no longer passes its checks");
            continue;
        };
        for (sha256, surface) in accepted.terrain {
            let path = dir.join(&row.id).join(sha256.to_string());
            let opened = GeoRaster::open(&path).and_then(|raster| {
                let pyramid = Pyramid::load_or_build(&path, &raster, &sha256, &extent)?;
                Ok((raster, pyramid))
            });
            match opened {
                Ok((raster, pyramid)) => layers.push(PackageLayer {
                    package: row.id.clone(),
                    surface,
                    raster,
                    extent: extent.clone(),
                    pyramid,
                }),
                Err(error) => {
                    tracing::error!(id = %row.id, %error, "world package terrain unreadable; GLO-30 answers there");
                }
            }
        }
    }
    layers
}

/// Removes uploads and staging folders, which start with `.`, package folders with no row, and
/// pyramids a crash left half written in the kept ones.
fn sweep(dir: &Path, kept: &BTreeSet<String>) {
    let entries = |dir: &Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                )
            })
            .collect::<Vec<_>>()
    };
    let part = format!(".{}", crate::terrain::PYRAMID_PART_EXTENSION);
    let in_kept = kept.iter().flat_map(|id| entries(&dir.join(id)));
    let half_written = in_kept.filter(|(name, _)| name.ends_with(&part));
    let unkept = entries(dir)
        .into_iter()
        .filter(|(name, _)| name.starts_with('.') || (is_package_id(name) && !kept.contains(name)));
    for (_, path) in unkept.chain(half_written) {
        drop(Leftover(path));
    }
}

async fn remove_dir(path: &Path) {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "world package folder not removed yet");
        }
    }
}

#[cfg(test)]
mod tests;
