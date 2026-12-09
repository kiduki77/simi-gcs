-- var/basemap.mbtiles. MBTiles 1.3 readers see the base layer through the `tiles` view and
-- `metadata`; the satellite layer and the regions are ours.

CREATE TABLE metadata (
    name TEXT NOT NULL PRIMARY KEY,
    value TEXT NOT NULL
);

INSERT INTO metadata (name, value) VALUES
    ('name', 'Simi GCS basemap'),
    ('format', 'png'),
    ('type', 'baselayer'),
    ('version', '1'),
    ('minzoom', '6'),
    ('maxzoom', '19');

CREATE TABLE layer_tiles (
    layer TEXT NOT NULL CHECK (layer IN ('base', 'satellite')),
    zoom_level INTEGER NOT NULL,
    tile_column INTEGER NOT NULL,
    -- TMS: 0 is the southern row.
    tile_row INTEGER NOT NULL,
    tile_data BLOB NOT NULL,
    PRIMARY KEY (layer, zoom_level, tile_column, tile_row)
) WITHOUT ROWID;

CREATE VIEW tiles AS
    SELECT zoom_level, tile_column, tile_row, tile_data FROM layer_tiles WHERE layer = 'base';

CREATE TABLE gcs_regions (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    west REAL NOT NULL,
    south REAL NOT NULL,
    east REAL NOT NULL,
    north REAL NOT NULL,
    -- Comma-separated layer names.
    layers TEXT NOT NULL,
    min_zoom INTEGER NOT NULL,
    max_zoom INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('downloading', 'complete', 'partial')),
    -- Tiles V-World had none of, such as open sea.
    missing INTEGER NOT NULL DEFAULT 0,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    ended_at INTEGER
);

-- Which region holds which tile. A tile lives while any region holds it.
CREATE TABLE gcs_region_tiles (
    region_id INTEGER NOT NULL REFERENCES gcs_regions (id) ON DELETE CASCADE,
    layer TEXT NOT NULL,
    zoom_level INTEGER NOT NULL,
    tile_column INTEGER NOT NULL,
    tile_row INTEGER NOT NULL,
    PRIMARY KEY (region_id, layer, zoom_level, tile_column, tile_row),
    FOREIGN KEY (layer, zoom_level, tile_column, tile_row)
        REFERENCES layer_tiles (layer, zoom_level, tile_column, tile_row)
) WITHOUT ROWID;

CREATE INDEX gcs_region_tiles_by_tile
    ON gcs_region_tiles (layer, zoom_level, tile_column, tile_row);
