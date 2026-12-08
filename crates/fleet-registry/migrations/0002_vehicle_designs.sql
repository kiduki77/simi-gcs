-- Design files as imported, by their digest. A file is never changed or removed, so a vehicle's
-- design reference always resolves to the bytes it was linked with. One spec revision has one
-- file.
CREATE TABLE vehicle_designs (
    content_hash TEXT PRIMARY KEY CHECK (length(content_hash) = 64),
    design_id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    file BLOB NOT NULL,
    imported_at INTEGER NOT NULL,
    UNIQUE (design_id, revision)
) STRICT;

ALTER TABLE registry_vehicles
    ADD COLUMN design_hash TEXT REFERENCES vehicle_designs (content_hash);
