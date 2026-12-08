-- Vehicle config pushes and approvals (spec FLT-21, FLT-22). Times are Unix
-- milliseconds. Nothing here holds a secret: documents name secrets by
-- reference and only digests and paths are kept.
CREATE TABLE config_jobs (
    job_id TEXT PRIMARY KEY,
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 250),
    request_id TEXT NOT NULL UNIQUE,
    digest TEXT NOT NULL,
    from_digest TEXT NOT NULL,
    dry_run INTEGER NOT NULL CHECK (dry_run IN (0, 1)),
    restart INTEGER NOT NULL CHECK (restart IN (0, 1)),
    changed_json TEXT NOT NULL CHECK (json_valid(changed_json)),
    by_user TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    state_json TEXT NOT NULL CHECK (json_valid(state_json))
) STRICT;

CREATE INDEX config_jobs_by_vehicle ON config_jobs (sysid, started_at);

-- One approval per vehicle: the last token an admin approved.
CREATE TABLE config_approvals (
    sysid INTEGER PRIMARY KEY CHECK (sysid BETWEEN 1 AND 250),
    token TEXT NOT NULL,
    digest TEXT NOT NULL,
    approved_by TEXT NOT NULL,
    approved_at INTEGER NOT NULL
) STRICT;
