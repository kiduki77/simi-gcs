-- V-World layers kept for offline use (spec MIS-36). A region is a box an admin chose. A layer's
-- fetch row and its features are replaced together, so the features are always those of the
-- fetch the row describes. A failed fetch changes neither. Times are Unix milliseconds;
-- boxes are EPSG:4326 degrees.
CREATE TABLE spatial_regions (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    west REAL NOT NULL,
    south REAL NOT NULL,
    east REAL NOT NULL,
    north REAL NOT NULL,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE spatial_layer_fetches (
    region_id INTEGER NOT NULL REFERENCES spatial_regions (id),
    layer TEXT NOT NULL,
    fetched_at INTEGER NOT NULL,
    source_updated_at INTEGER,
    feature_count INTEGER NOT NULL CHECK (feature_count >= 0),
    status TEXT NOT NULL CHECK (status IN ('complete', 'partial')),
    PRIMARY KEY (region_id, layer)
) STRICT;

CREATE TABLE spatial_features (
    region_id INTEGER NOT NULL,
    layer TEXT NOT NULL,
    feature_id TEXT NOT NULL,
    geometry TEXT NOT NULL,
    properties_json TEXT NOT NULL,
    west REAL NOT NULL,
    south REAL NOT NULL,
    east REAL NOT NULL,
    north REAL NOT NULL,
    PRIMARY KEY (region_id, layer, feature_id),
    FOREIGN KEY (region_id, layer) REFERENCES spatial_layer_fetches (region_id, layer)
) STRICT;

CREATE INDEX spatial_features_by_layer ON spatial_features (layer, west, east);
