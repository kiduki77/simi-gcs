-- The sorties this GCS holds in its archive, one row per (device, sortie) at the generation held.
-- The files live under the archive root; these rows only say which are held and what they hash to.
CREATE TABLE sorties (
    device_id TEXT NOT NULL,
    sortie_id TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK (generation >= 1),
    origin TEXT NOT NULL CHECK (origin IN ('real', 'sim')),
    sysid INTEGER CHECK (sysid BETWEEN 1 AND 250),
    armed_at_ms INTEGER,
    disarmed_at_ms INTEGER,
    end_reason TEXT CHECK (end_reason IN ('disarm', 'disarm_unseen', 'unknown')),
    holding TEXT NOT NULL CHECK (holding IN ('all', 'some')),
    archive_state TEXT NOT NULL DEFAULT 'ok'
        CHECK (archive_state IN ('ok', 'files_missing', 'hash_mismatch')),
    indexed_at_ms INTEGER NOT NULL,
    PRIMARY KEY (device_id, sortie_id)
) WITHOUT ROWID;

CREATE TABLE sortie_files (
    device_id TEXT NOT NULL,
    sortie_id TEXT NOT NULL,
    path TEXT NOT NULL,
    role TEXT NOT NULL,
    sha256 TEXT NOT NULL CHECK (length(sha256) = 64),
    bytes INTEGER NOT NULL CHECK (bytes >= 0),
    PRIMARY KEY (device_id, sortie_id, path),
    FOREIGN KEY (device_id, sortie_id) REFERENCES sorties (device_id, sortie_id) ON DELETE CASCADE
) WITHOUT ROWID;
