-- The geofence registry. polygon_geojson is a GeoJSON Polygon geometry,
-- one ring of [lon, lat]. applies_to_json is null for every vehicle or a
-- non-empty array of sysids. revision counts the writes of a name from 1.
-- updated_at is Unix milliseconds.
CREATE TABLE fences (
    name TEXT PRIMARY KEY CHECK (length(name) BETWEEN 1 AND 64),
    kind TEXT NOT NULL CHECK (kind IN ('keep_in', 'keep_out')),
    polygon_geojson TEXT NOT NULL,
    applies_to_json TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    updated_by TEXT NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
