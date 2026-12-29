-- Ids are never given twice (#137). A deleted region's id has gone out, in `/basemap/regions/{id}`,
-- `/basemap/downloads/{id}` and the app stream, so a stale request must not reach a newer region.
-- SQLite gives the largest live id plus one. Adding AUTOINCREMENT means rebuilding the table, and
-- dropping the old `gcs_regions` would cascade-delete every region's `gcs_region_tiles`. Instead
-- the table keeps the largest id a deleted row had, and an insert takes one past both it and the
-- largest live id.

CREATE TABLE gcs_regions_id_floor (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_id INTEGER NOT NULL CHECK (last_id >= 0)
) STRICT;
INSERT INTO gcs_regions_id_floor (id, last_id) VALUES (1, 0);
CREATE TRIGGER gcs_regions_keep_id_floor AFTER DELETE ON gcs_regions
BEGIN
    UPDATE gcs_regions_id_floor SET last_id = max(last_id, OLD.id);
END;
