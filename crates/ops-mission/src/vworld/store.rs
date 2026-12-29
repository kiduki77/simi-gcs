//! The kept regions, layer fetches and features in `gcs.db`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use simi_store::rusqlite::{self, OptionalExtension, Row, params};
use simi_store::{Durability, Store, StoreError};
use utoipa::ToSchema;

use super::Bbox;
use super::client::Feature;
use super::layers::{LayerKind, layers_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FetchStatus {
    /// Every box and page arrived.
    Complete,
    /// Cancelled part way, or V-World sent fewer features than it counted. What arrived is kept.
    Partial,
}

impl FetchStatus {
    fn as_str(self) -> &'static str {
        match self {
            FetchStatus::Complete => "complete",
            FetchStatus::Partial => "partial",
        }
    }

    fn parse(text: &str) -> rusqlite::Result<FetchStatus> {
        match text {
            "complete" => Ok(FetchStatus::Complete),
            "partial" => Ok(FetchStatus::Partial),
            _ => Err(rusqlite::Error::InvalidColumnType(
                0,
                "status".into(),
                rusqlite::types::Type::Text,
            )),
        }
    }
}

/// The last kept fetch of one layer in one region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerFetch {
    pub fetched_at: i64,
    /// When V-World last changed the data, if its answer said.
    pub source_updated_at: Option<i64>,
    pub feature_count: u64,
    pub status: FetchStatus,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegionRow {
    pub id: i64,
    pub name: String,
    pub bbox: Bbox,
    pub created_by: String,
    pub created_at: i64,
    /// By layer ID. A layer never kept is absent.
    pub fetches: BTreeMap<String, LayerFetch>,
}

/// One kept feature with the fetch it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct FeatureRow {
    pub region_id: i64,
    pub layer: String,
    pub feature_id: String,
    pub geometry: String,
    pub properties: String,
    pub fetch: LayerFetch,
}

#[derive(Clone)]
pub struct SpatialStore {
    store: Store,
}

impl SpatialStore {
    /// The store must have [`crate::MIGRATIONS`] applied.
    pub fn new(store: Store) -> SpatialStore {
        SpatialStore { store }
    }

    pub async fn create_region(
        &self,
        name: String,
        bbox: Bbox,
        created_by: String,
        created_at: i64,
    ) -> Result<RegionRow, StoreError> {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    // An id is never given twice (#137).
                    "INSERT INTO spatial_regions (id, name, west, south, east, north, created_by,
                     created_at)
                     VALUES ((SELECT max(coalesce((SELECT max(id) FROM spatial_regions), 0), last_id) + 1 FROM spatial_regions_id_floor),
                         ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![name, bbox.west, bbox.south, bbox.east, bbox.north, created_by, created_at],
                )?;
                Ok(RegionRow {
                    id: tx.last_insert_rowid(),
                    name,
                    bbox,
                    created_by,
                    created_at,
                    fetches: BTreeMap::new(),
                })
            })
            .await
    }

    pub async fn regions(&self) -> Result<Vec<RegionRow>, StoreError> {
        self.store
            .read(|conn| {
                let mut regions: Vec<RegionRow> = conn
                    .prepare(
                        "SELECT id, name, west, south, east, north, created_by, created_at
                         FROM spatial_regions ORDER BY id",
                    )?
                    .query_map([], region_row)?
                    .collect::<rusqlite::Result<_>>()?;
                let mut fetches = conn.prepare(
                    "SELECT region_id, layer, fetched_at, source_updated_at, feature_count, status
                     FROM spatial_layer_fetches",
                )?;
                let mut rows = fetches.query([])?;
                while let Some(row) = rows.next()? {
                    let region_id: i64 = row.get(0)?;
                    let layer: String = row.get(1)?;
                    let fetch = layer_fetch(row, 2)?;
                    if let Some(region) = regions.iter_mut().find(|r| r.id == region_id) {
                        region.fetches.insert(layer, fetch);
                    }
                }
                Ok(regions)
            })
            .await
    }

    pub async fn region(&self, id: i64) -> Result<Option<RegionRow>, StoreError> {
        Ok(self.regions().await?.into_iter().find(|r| r.id == id))
    }

    /// `false` when there was no such region.
    pub async fn delete_region(&self, id: i64) -> Result<bool, StoreError> {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute("DELETE FROM spatial_features WHERE region_id = ?1", [id])?;
                tx.execute(
                    "DELETE FROM spatial_layer_fetches WHERE region_id = ?1",
                    [id],
                )?;
                Ok(tx.execute("DELETE FROM spatial_regions WHERE id = ?1", [id])? == 1)
            })
            .await
    }

    /// Replaces `layer`'s fetch and features in `region_id` with these, in one transaction.
    /// `false` when the region is gone.
    pub async fn replace_layer(
        &self,
        region_id: i64,
        layer: &'static str,
        fetch: LayerFetch,
        features: Vec<Feature>,
    ) -> Result<bool, StoreError> {
        self.store
            .write(Durability::Normal, move |tx| {
                let exists = tx
                    .query_row("SELECT 1 FROM spatial_regions WHERE id = ?1", [region_id], |_| Ok(()))
                    .optional()?
                    .is_some();
                if !exists {
                    return Ok(false);
                }
                tx.execute(
                    "DELETE FROM spatial_features WHERE region_id = ?1 AND layer = ?2",
                    params![region_id, layer],
                )?;
                tx.execute(
                    "INSERT INTO spatial_layer_fetches
                     (region_id, layer, fetched_at, source_updated_at, feature_count, status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (region_id, layer) DO UPDATE SET
                     fetched_at = excluded.fetched_at, source_updated_at = excluded.source_updated_at,
                     feature_count = excluded.feature_count, status = excluded.status",
                    params![
                        region_id,
                        layer,
                        fetch.fetched_at,
                        fetch.source_updated_at,
                        i64::try_from(fetch.feature_count).unwrap_or(i64::MAX),
                        fetch.status.as_str()
                    ],
                )?;
                let mut insert = tx.prepare(
                    "INSERT INTO spatial_features
                     (region_id, layer, feature_id, geometry, properties_json, west, south, east, north)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )?;
                for feature in &features {
                    insert.execute(params![
                        region_id,
                        layer,
                        feature.feature_id,
                        feature.geometry,
                        feature.properties,
                        feature.bbox.west,
                        feature.bbox.south,
                        feature.bbox.east,
                        feature.bbox.north
                    ])?;
                }
                Ok(true)
            })
            .await
    }

    /// Kept features of `kind` whose box meets `bbox`, at most `limit` of them. A feature kept in
    /// two regions comes once, from the newer fetch. The flag says whether more were left out.
    pub async fn features(
        &self,
        kind: LayerKind,
        bbox: Bbox,
        limit: usize,
    ) -> Result<(Vec<FeatureRow>, bool), StoreError> {
        let layers: Vec<&'static str> = layers_of(kind).map(|layer| layer.id).collect();
        self.store
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT f.region_id, f.layer, f.feature_id, f.geometry, f.properties_json,
                            l.fetched_at, l.source_updated_at, l.feature_count, l.status
                     FROM spatial_features f
                     JOIN spatial_layer_fetches l
                       ON l.region_id = f.region_id AND l.layer = f.layer
                     WHERE f.layer IN (SELECT value FROM json_each(?1))
                       AND f.east >= ?2 AND f.west <= ?3 AND f.north >= ?4 AND f.south <= ?5
                     ORDER BY l.fetched_at DESC, f.region_id, f.layer, f.feature_id",
                )?;
                let layers = serde_json::to_string(&layers).expect("layer IDs serialize");
                let mut rows = statement.query(params![
                    layers, bbox.west, bbox.east, bbox.south, bbox.north
                ])?;
                let mut seen = BTreeSet::new();
                let mut features = Vec::new();
                while let Some(row) = rows.next()? {
                    let layer: String = row.get(1)?;
                    let feature_id: String = row.get(2)?;
                    if !seen.insert((layer.clone(), feature_id.clone())) {
                        continue;
                    }
                    if features.len() == limit {
                        return Ok((features, true));
                    }
                    features.push(FeatureRow {
                        region_id: row.get(0)?,
                        layer,
                        feature_id,
                        geometry: row.get(3)?,
                        properties: row.get(4)?,
                        fetch: layer_fetch(row, 5)?,
                    });
                }
                Ok((features, false))
            })
            .await
    }
}

fn region_row(row: &Row<'_>) -> rusqlite::Result<RegionRow> {
    Ok(RegionRow {
        id: row.get(0)?,
        name: row.get(1)?,
        bbox: Bbox {
            west: row.get(2)?,
            south: row.get(3)?,
            east: row.get(4)?,
            north: row.get(5)?,
        },
        created_by: row.get(6)?,
        created_at: row.get(7)?,
        fetches: BTreeMap::new(),
    })
}

/// The fetch columns `fetched_at, source_updated_at, feature_count, status` from `first`.
fn layer_fetch(row: &Row<'_>, first: usize) -> rusqlite::Result<LayerFetch> {
    let count: i64 = row.get(first + 2)?;
    let status: String = row.get(first + 3)?;
    Ok(LayerFetch {
        fetched_at: row.get(first)?,
        source_updated_at: row.get(first + 1)?,
        feature_count: u64::try_from(count).unwrap_or(0),
        status: FetchStatus::parse(&status)?,
    })
}
