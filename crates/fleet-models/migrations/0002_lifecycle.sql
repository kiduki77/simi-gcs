-- The model lifecycle (G5-22). A revocation lives only in model_revocations and outlives the
-- models row (a tombstone). Times are Unix milliseconds.

ALTER TABLE models ADD COLUMN approval TEXT NOT NULL DEFAULT 'pending'
    CHECK (approval IN ('pending', 'approved'));
ALTER TABLE models ADD COLUMN approved_by TEXT;
ALTER TABLE models ADD COLUMN approved_at INTEGER;
ALTER TABLE models ADD COLUMN approval_basis TEXT
    CHECK (approval_basis IN ('standard', 'exception'));
ALTER TABLE models ADD COLUMN approval_reason TEXT;
ALTER TABLE models ADD COLUMN evidence_digest TEXT;
ALTER TABLE models ADD COLUMN counted_studio INTEGER;
ALTER TABLE models ADD COLUMN counted_person INTEGER;
ALTER TABLE models ADD COLUMN archived_by TEXT;
ALTER TABLE models ADD COLUMN archived_at INTEGER;

CREATE TRIGGER models_lifecycle_insert BEFORE INSERT ON models
WHEN (NEW.approval = 'pending' AND (NEW.approved_by IS NOT NULL OR NEW.approved_at IS NOT NULL
        OR NEW.approval_basis IS NOT NULL OR NEW.approval_reason IS NOT NULL
        OR NEW.evidence_digest IS NOT NULL OR NEW.counted_studio IS NOT NULL
        OR NEW.counted_person IS NOT NULL))
    OR (NEW.approval = 'approved' AND (NEW.approved_by IS NULL OR NEW.approved_at IS NULL
        OR NEW.approval_basis IS NULL OR NEW.approval_reason IS NULL
        OR NEW.evidence_digest IS NULL OR NEW.counted_studio IS NULL
        OR NEW.counted_person IS NULL))
    OR ((NEW.archived_by IS NULL) <> (NEW.archived_at IS NULL))
BEGIN
    SELECT RAISE(ABORT, 'model lifecycle columns disagree');
END;

CREATE TRIGGER models_lifecycle_update BEFORE UPDATE ON models
WHEN (NEW.approval = 'pending' AND (NEW.approved_by IS NOT NULL OR NEW.approved_at IS NOT NULL
        OR NEW.approval_basis IS NOT NULL OR NEW.approval_reason IS NOT NULL
        OR NEW.evidence_digest IS NOT NULL OR NEW.counted_studio IS NOT NULL
        OR NEW.counted_person IS NOT NULL))
    OR (NEW.approval = 'approved' AND (NEW.approved_by IS NULL OR NEW.approved_at IS NULL
        OR NEW.approval_basis IS NULL OR NEW.approval_reason IS NULL
        OR NEW.evidence_digest IS NULL OR NEW.counted_studio IS NULL
        OR NEW.counted_person IS NULL))
    OR (OLD.approval = 'approved' AND NEW.approval = 'pending')
    OR ((NEW.archived_by IS NULL) <> (NEW.archived_at IS NULL))
    OR (OLD.archived_at IS NOT NULL AND NEW.archived_at IS NOT OLD.archived_at)
BEGIN
    SELECT RAISE(ABORT, 'model lifecycle change not allowed');
END;

CREATE TABLE model_evidence (
    id INTEGER PRIMARY KEY,
    model_sha256 TEXT NOT NULL REFERENCES models (sha256) ON DELETE CASCADE,
    source TEXT NOT NULL CHECK (source IN ('studio_simulation', 'person_entered')),
    -- payload_sha256 for a signed record, the person-record digest otherwise.
    digest TEXT NOT NULL,
    verdict TEXT NOT NULL CHECK (verdict IN ('pass', 'fail', 'inconclusive')),
    signer_fingerprint TEXT,
    file_sha256 TEXT,
    -- The original file bytes, re-verified for the detail route.
    signed_file BLOB,
    signed_bytes INTEGER NOT NULL,
    -- JSON. Studio run, fidelity and record counts, or kind, passed, summary and metrics.
    summary TEXT NOT NULL,
    added_by TEXT NOT NULL,
    added_at INTEGER NOT NULL,
    CHECK ((source = 'studio_simulation') = (signer_fingerprint IS NOT NULL
        AND file_sha256 IS NOT NULL AND signed_file IS NOT NULL)),
    CHECK ((source = 'person_entered') = (signer_fingerprint IS NULL AND file_sha256 IS NULL
        AND signed_file IS NULL AND signed_bytes = 0)),
    CHECK (signed_bytes = coalesce(length(signed_file), 0))
) STRICT;

CREATE UNIQUE INDEX model_evidence_payload ON model_evidence (model_sha256, digest)
    WHERE source = 'studio_simulation';

CREATE TABLE model_revocations (
    -- No foreign key: the row outlives the models row.
    sha256 TEXT PRIMARY KEY,
    revoked_by TEXT NOT NULL,
    revoked_at INTEGER NOT NULL,
    reason TEXT NOT NULL
) STRICT;

CREATE TRIGGER model_revocations_need_approval BEFORE INSERT ON model_revocations
WHEN NOT EXISTS (SELECT 1 FROM models WHERE sha256 = NEW.sha256 AND approval = 'approved')
BEGIN
    SELECT RAISE(ABORT, 'only an approved model is revoked');
END;
