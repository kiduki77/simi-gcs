-- What an imported sortie carried beside its vehicle files (spec REC-23): the archive's
-- sortie.json and its GCS context files, verbatim, with the signer that vouched for them. A later
-- export takes the source fields and the context from here. One row per held sortie, at the
-- generation held; index::put drops a row of another generation.
CREATE TABLE sortie_context (
    device_id TEXT NOT NULL,
    sortie_id TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK (generation >= 1),
    signer_fingerprint TEXT NOT NULL CHECK (length(signer_fingerprint) = 64),
    trust TEXT NOT NULL CHECK (trust IN ('own', 'accepted')),
    archive_sha256 TEXT NOT NULL CHECK (length(archive_sha256) = 64),
    sortie_json TEXT NOT NULL,
    gcs_events TEXT,
    cameras TEXT,
    flown_plan TEXT,
    imported_at_ms INTEGER NOT NULL,
    PRIMARY KEY (device_id, sortie_id),
    FOREIGN KEY (device_id, sortie_id) REFERENCES sorties (device_id, sortie_id) ON DELETE CASCADE
) WITHOUT ROWID;
