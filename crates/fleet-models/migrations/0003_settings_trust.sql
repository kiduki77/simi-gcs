-- Record-trust fingerprints, AI thresholds, the model store location (G5-23). Times are Unix
-- milliseconds.

CREATE TABLE model_record_signers (
    fingerprint TEXT PRIMARY KEY
        CHECK (length(fingerprint) = 64 AND fingerprint NOT GLOB '*[^0-9a-f]*'),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    added_by TEXT NOT NULL,
    added_at INTEGER NOT NULL
) STRICT;

CREATE TABLE model_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    latency_ms INTEGER NOT NULL CHECK (latency_ms BETWEEN 1 AND 10000),
    fps_ratio REAL NOT NULL CHECK (fps_ratio > 0 AND fps_ratio <= 1),
    drop_pct REAL NOT NULL CHECK (drop_pct >= 0 AND drop_pct <= 100),
    -- Incremented by every threshold write, so a late publish of an older commit is dropped.
    version INTEGER NOT NULL DEFAULT 0,
    store_id TEXT NOT NULL CHECK (length(store_id) = 32),
    -- NULL: the default store (Config.artifacts).
    store_path TEXT,
    previous_store_path TEXT,
    updated_by TEXT,
    updated_at INTEGER
) STRICT;
INSERT INTO model_settings (id, latency_ms, fps_ratio, drop_pct, store_id)
VALUES (1, 80, 0.8, 5.0, lower(hex(randomblob(16))));

-- A blob name that may exist in blobs/ without a models row, recorded by the GCS itself.
-- Written by every delete in its row transaction and by an upload before its rename; removed
-- when the file is gone or the models row is inserted. Adoption accepts these names. No foreign
-- key: the models row is absent by definition.
CREATE TABLE model_blob_pending (
    sha256 TEXT PRIMARY KEY
        CHECK (length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
    reason TEXT NOT NULL CHECK (reason IN ('delete', 'upload')),
    recorded_at INTEGER NOT NULL
) STRICT;
