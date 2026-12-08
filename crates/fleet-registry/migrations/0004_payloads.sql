-- Physical payloads (spec FLT-13). A removed unit keeps its row, because mount history names it.
-- A serial is unique per part among units still in use.
CREATE TABLE payload_units (
    id TEXT PRIMARY KEY CHECK (length(id) = 36),
    part_id TEXT NOT NULL,
    part_revision INTEGER NOT NULL CHECK (part_revision >= 1),
    part_kind TEXT NOT NULL
        CHECK (part_kind IN ('camera', 'gimbal', 'gimbal_camera', 'misc_payload')),
    serial TEXT CHECK (serial IS NULL OR serial <> ''),
    notes TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    removed_at INTEGER
) STRICT;

CREATE UNIQUE INDEX payload_units_serial ON payload_units (part_id, serial)
    WHERE removed_at IS NULL AND serial IS NOT NULL;

-- Which unit sat on which station of which vehicle, and when (FLT-14, FLT-15). Times are the
-- audit log's: the `at` of the audit row written in the same transaction. A row is closed once
-- and never changed again, so the history of any past moment stays as it was.
CREATE TABLE mounts (
    id TEXT PRIMARY KEY CHECK (length(id) = 36),
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 250),
    station TEXT NOT NULL,
    unit TEXT NOT NULL REFERENCES payload_units (id),
    part_id TEXT NOT NULL,
    part_revision INTEGER NOT NULL CHECK (part_revision >= 1),
    component INTEGER NOT NULL CHECK (component BETWEEN 1 AND 255),
    mounted_at TEXT NOT NULL,
    mounted_by TEXT NOT NULL,
    unmounted_at TEXT,
    unmounted_by TEXT,
    CHECK ((unmounted_at IS NULL) = (unmounted_by IS NULL)),
    CHECK (unmounted_at IS NULL OR unmounted_at >= mounted_at)
) STRICT;

-- A unit is on at most one station of one vehicle, and a station holds at most one unit.
CREATE UNIQUE INDEX mounts_unit_open ON mounts (unit) WHERE unmounted_at IS NULL;
CREATE UNIQUE INDEX mounts_station_open ON mounts (sysid, station) WHERE unmounted_at IS NULL;
CREATE INDEX mounts_vehicle ON mounts (sysid, mounted_at);

CREATE TRIGGER mounts_close_only BEFORE UPDATE ON mounts
WHEN OLD.unmounted_at IS NOT NULL
    OR NEW.unmounted_at IS NULL
    OR NEW.id IS NOT OLD.id
    OR NEW.sysid IS NOT OLD.sysid
    OR NEW.station IS NOT OLD.station
    OR NEW.unit IS NOT OLD.unit
    OR NEW.part_id IS NOT OLD.part_id
    OR NEW.part_revision IS NOT OLD.part_revision
    OR NEW.component IS NOT OLD.component
    OR NEW.mounted_at IS NOT OLD.mounted_at
    OR NEW.mounted_by IS NOT OLD.mounted_by
BEGIN
    SELECT RAISE(ABORT, 'mount history is append-only');
END;

CREATE TRIGGER mounts_keep BEFORE DELETE ON mounts
BEGIN
    SELECT RAISE(ABORT, 'mount history is append-only');
END;
