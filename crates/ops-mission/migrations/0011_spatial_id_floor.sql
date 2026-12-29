-- Ids are never given twice (#137). A deleted region's id has gone out, in `/spatial/regions/{id}`
-- and busy errors, so a stale refresh or delete must not reach a newer region. SQLite gives the
-- largest live id plus one. Adding AUTOINCREMENT means rebuilding the table, which
-- `spatial_layer_fetches` references. Instead the table keeps the largest id a deleted row had, and
-- an insert takes one past both it and the largest live id.

CREATE TABLE spatial_regions_id_floor (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_id INTEGER NOT NULL CHECK (last_id >= 0)
) STRICT;
INSERT INTO spatial_regions_id_floor (id, last_id) VALUES (1, 0);
CREATE TRIGGER spatial_regions_keep_id_floor AFTER DELETE ON spatial_regions
BEGIN
    UPDATE spatial_regions_id_floor SET last_id = max(last_id, OLD.id);
END;
