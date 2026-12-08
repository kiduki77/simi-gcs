-- Times are Unix milliseconds. JSON columns hold the API shapes as written.
CREATE TABLE models (
    model_id TEXT PRIMARY KEY,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE model_versions (
    model_id TEXT NOT NULL REFERENCES models (model_id),
    version TEXT NOT NULL,
    release_digest TEXT NOT NULL UNIQUE,
    blob_sha256 TEXT NOT NULL,
    blob_size INTEGER NOT NULL,
    source_format TEXT NOT NULL CHECK (source_format IN ('dxmodel', 'onnx')),
    output_adapter TEXT NOT NULL,
    lifecycle TEXT NOT NULL CHECK (lifecycle IN ('validation_failed', 'awaiting_approval')),
    signature_state TEXT NOT NULL CHECK (signature_state IN ('unsigned', 'unknown_key', 'verified')),
    signature_key_id TEXT,
    labels TEXT NOT NULL,
    manifest TEXT NOT NULL,
    inspection TEXT NOT NULL,
    checks TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (model_id, version)
) STRICT;

-- An import outlives a restart. One that was checking when the GCS stopped
-- is marked interrupted at the next start and can be checked again.
CREATE TABLE model_imports (
    id TEXT PRIMARY KEY,
    source_format TEXT NOT NULL CHECK (source_format IN ('dxmodel', 'onnx')),
    filename TEXT NOT NULL,
    state TEXT NOT NULL
        CHECK (state IN ('checking', 'interrupted', 'needs_settings', 'registered', 'rejected')),
    blob_sha256 TEXT NOT NULL,
    blob_size INTEGER NOT NULL,
    checks TEXT NOT NULL,
    rejection TEXT,
    draft TEXT,
    confirmation TEXT,
    model_id TEXT,
    version TEXT,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE INDEX model_imports_state ON model_imports (state);
