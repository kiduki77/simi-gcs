-- The hardware form, as JSON (fleet_registry::Hardware).
ALTER TABLE registry_vehicles ADD COLUMN hardware TEXT NOT NULL DEFAULT '{}';

-- One row per companion device this GCS ever paired, by device id. A released
-- device keeps its row and its last sysid, so the same board gets its number
-- back; only a paired device holds its sysid against other boards. Times are
-- Unix milliseconds.
CREATE TABLE devices (
    device_id TEXT PRIMARY KEY,
    public_key TEXT NOT NULL,
    address TEXT NOT NULL,
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 250),
    encryption_key TEXT NOT NULL,
    encryption_key_epoch INTEGER NOT NULL CHECK (encryption_key_epoch >= 0),
    paired_at INTEGER NOT NULL,
    released_at INTEGER,
    -- A re-pairing replaced the encryption key: the new epoch, when, and who
    -- acknowledged it.
    key_changed_epoch INTEGER,
    key_changed_at INTEGER,
    key_change_acknowledged_by TEXT,
    key_change_acknowledged_at INTEGER
) STRICT;

CREATE UNIQUE INDEX devices_paired_sysid ON devices (sysid) WHERE released_at IS NULL;

-- Enrollment candidates an admin hid, by device id. A hidden device that
-- beacons again is counted, not listed.
CREATE TABLE hidden_candidates (
    device_id TEXT PRIMARY KEY,
    hidden_at INTEGER NOT NULL
) STRICT;
