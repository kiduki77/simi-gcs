//! `var/basemap.mbtiles`: tiles by layer, the regions, and which region holds which tile.
//!
//! A tile and the row saying which region holds it are written in one transaction, and a
//! region's delete drops its rows and every tile no other region holds in another. So after a
//! crash at any point each held tile is present and no tile is held by nobody.

use simi_store::rusqlite::{self, OptionalExtension, Row, params};
use simi_store::{Durability, MigrationSet, Store, StoreError};

use super::{BasemapRegionStatus, TileId, TileLayer};
use crate::vworld::Bbox;

pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("basemap", ["0001_basemap", "0002_basemap_id_floor"]);

#[derive(Debug, Clone, PartialEq)]
pub struct RegionRow {
    pub id: i64,
    pub name: String,
    pub bbox: Bbox,
    pub layers: Vec<TileLayer>,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub status: BasemapRegionStatus,
    pub missing: u64,
    pub failed: u64,
    pub created_by: String,
    pub created_at: i64,
    pub ended_at: Option<i64>,
    pub tiles: u64,
    pub bytes: u64,
}

pub struct NewRegion {
    pub name: String,
    pub bbox: Bbox,
    pub layers: Vec<TileLayer>,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub created_by: String,
    pub created_at: i64,
}

#[derive(Clone)]
pub struct TileStore {
    store: Store,
}

impl TileStore {
    /// Migrates `store` and marks every region a stopped process left `downloading` as
    /// `partial`, since what it wrote is kept.
    pub async fn open(store: Store) -> Result<TileStore, StoreError> {
        store.migrate(&[MIGRATIONS]).await?;
        store
            .write(Durability::Critical, |tx| {
                tx.execute(
                    "UPDATE gcs_regions SET status = 'partial' WHERE status = 'downloading'",
                    [],
                )?;
                Ok::<_, StoreError>(())
            })
            .await?;
        Ok(TileStore { store })
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub async fn tile(&self, layer: TileLayer, id: TileId) -> Result<Option<Vec<u8>>, StoreError> {
        self.store
            .read(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT tile_data FROM layer_tiles WHERE layer = ?1 AND zoom_level = ?2
                         AND tile_column = ?3 AND tile_row = ?4",
                        params![layer.id(), id.z, id.x, id.tms_row()],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
            .await
    }

    /// Keeps a new `downloading` region and makes it hold every wanted tile already kept.
    /// Returns its ID and the wanted tiles still to fetch.
    pub async fn create_region(
        &self,
        region: NewRegion,
        wanted: Vec<(TileLayer, TileId)>,
    ) -> Result<(i64, Vec<(TileLayer, TileId)>), StoreError> {
        self.store
            .write(Durability::Critical, move |tx| {
                let layers = region
                    .layers
                    .iter()
                    .map(|layer| layer.id())
                    .collect::<Vec<_>>()
                    .join(",");
                tx.execute(
                    // An id is never given twice (#137).
                    "INSERT INTO gcs_regions (id, name, west, south, east, north, layers, min_zoom,
                     max_zoom, status, created_by, created_at)
                     VALUES ((SELECT max(coalesce((SELECT max(id) FROM gcs_regions), 0), last_id) + 1 FROM gcs_regions_id_floor),
                         ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'downloading', ?9, ?10)",
                    params![
                        region.name,
                        region.bbox.west,
                        region.bbox.south,
                        region.bbox.east,
                        region.bbox.north,
                        layers,
                        region.min_zoom,
                        region.max_zoom,
                        region.created_by,
                        region.created_at,
                    ],
                )?;
                let id = tx.last_insert_rowid();
                let mut hold = tx.prepare(
                    "INSERT INTO gcs_region_tiles
                     SELECT ?1, layer, zoom_level, tile_column, tile_row FROM layer_tiles
                     WHERE layer = ?2 AND zoom_level = ?3 AND tile_column = ?4 AND tile_row = ?5",
                )?;
                let mut todo = Vec::new();
                for (layer, tile) in wanted {
                    let held =
                        hold.execute(params![id, layer.id(), tile.z, tile.x, tile.tms_row()])?;
                    if held == 0 {
                        todo.push((layer, tile));
                    }
                }
                Ok::<_, StoreError>((id, todo))
            })
            .await
    }

    /// Keeps `tiles` for `region_id`, each with the row that says the region holds it.
    pub async fn put_tiles(
        &self,
        region_id: i64,
        tiles: Vec<(TileLayer, TileId, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        self.store
            .write(Durability::Normal, move |tx| {
                let mut tile = tx.prepare(
                    "INSERT INTO layer_tiles VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT DO UPDATE SET tile_data = excluded.tile_data",
                )?;
                let mut hold = tx.prepare(
                    "INSERT OR IGNORE INTO gcs_region_tiles VALUES (?1, ?2, ?3, ?4, ?5)",
                )?;
                for (layer, id, data) in tiles {
                    tile.execute(params![layer.id(), id.z, id.x, id.tms_row(), data])?;
                    hold.execute(params![region_id, layer.id(), id.z, id.x, id.tms_row()])?;
                }
                Ok::<_, StoreError>(())
            })
            .await
    }

    pub async fn end_region(
        &self,
        region_id: i64,
        status: BasemapRegionStatus,
        missing: u64,
        failed: u64,
        ended_at: i64,
    ) -> Result<(), StoreError> {
        self.store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "UPDATE gcs_regions SET status = ?2, missing = ?3, failed = ?4, ended_at = ?5
                     WHERE id = ?1",
                    params![
                        region_id,
                        status.as_str(),
                        count_sql(missing),
                        count_sql(failed),
                        ended_at
                    ],
                )?;
                Ok::<_, StoreError>(())
            })
            .await
    }

    /// Forgets a region and every tile no other region holds. `false` when there was none.
    pub async fn delete_region(&self, region_id: i64) -> Result<bool, StoreError> {
        self.store
            .write(Durability::Normal, move |tx| {
                let held: Vec<(String, i64, i64, i64)> = tx
                    .prepare(
                        "SELECT layer, zoom_level, tile_column, tile_row FROM gcs_region_tiles
                         WHERE region_id = ?1",
                    )?
                    .query_map([region_id], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                if tx.execute("DELETE FROM gcs_regions WHERE id = ?1", [region_id])? == 0 {
                    return Ok(false);
                }
                let mut orphan = tx.prepare(
                    "DELETE FROM layer_tiles WHERE layer = ?1 AND zoom_level = ?2
                     AND tile_column = ?3 AND tile_row = ?4 AND NOT EXISTS (
                         SELECT 1 FROM gcs_region_tiles h WHERE h.layer = ?1
                         AND h.zoom_level = ?2 AND h.tile_column = ?3 AND h.tile_row = ?4)",
                )?;
                for (layer, z, x, row) in held {
                    orphan.execute(params![layer, z, x, row])?;
                }
                Ok::<_, StoreError>(true)
            })
            .await
    }

    pub async fn region_exists(&self, region_id: i64) -> Result<bool, StoreError> {
        self.store
            .read(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT 1 FROM gcs_regions WHERE id = ?1",
                        [region_id],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some())
            })
            .await
    }

    /// Every region, oldest first, with the tiles it holds and their size.
    pub async fn regions(&self) -> Result<Vec<RegionRow>, StoreError> {
        self.store
            .read(|conn| {
                let rows = conn
                    .prepare(
                        "SELECT r.id, r.name, r.west, r.south, r.east, r.north, r.layers,
                         r.min_zoom, r.max_zoom, r.status, r.missing, r.failed, r.created_by,
                         r.created_at, r.ended_at, COUNT(t.tile_data), COALESCE(SUM(LENGTH(t.tile_data)), 0)
                         FROM gcs_regions r
                         LEFT JOIN gcs_region_tiles h ON h.region_id = r.id
                         LEFT JOIN layer_tiles t ON t.layer = h.layer
                             AND t.zoom_level = h.zoom_level AND t.tile_column = h.tile_column
                             AND t.tile_row = h.tile_row
                         GROUP BY r.id ORDER BY r.id",
                    )?
                    .query_map([], region_row)?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(rows)
            })
            .await
    }
}

fn region_row(row: &Row<'_>) -> rusqlite::Result<RegionRow> {
    let layers: String = row.get(6)?;
    let status: String = row.get(9)?;
    Ok(RegionRow {
        id: row.get(0)?,
        name: row.get(1)?,
        bbox: Bbox {
            west: row.get(2)?,
            south: row.get(3)?,
            east: row.get(4)?,
            north: row.get(5)?,
        },
        layers: layers
            .split(',')
            .map(|id| TileLayer::parse(id).ok_or_else(|| bad_column(6, "layers")))
            .collect::<rusqlite::Result<_>>()?,
        min_zoom: row.get(7)?,
        max_zoom: row.get(8)?,
        status: BasemapRegionStatus::parse(&status).ok_or_else(|| bad_column(9, "status"))?,
        missing: count(row.get(10)?),
        failed: count(row.get(11)?),
        created_by: row.get(12)?,
        created_at: row.get(13)?,
        ended_at: row.get(14)?,
        tiles: count(row.get(15)?),
        bytes: count(row.get(16)?),
    })
}

/// Counts are never negative in the file.
fn count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn count_sql(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn bad_column(index: usize, name: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(index, name.into(), rusqlite::types::Type::Text)
}
