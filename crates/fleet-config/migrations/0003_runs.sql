-- Runs that change many vehicles one at a time (spec FLT-20, FLT-24), and
-- each vehicle's step. Times are Unix milliseconds. Nothing here holds a
-- secret.
CREATE TABLE runs (
    run_id TEXT PRIMARY KEY,
    kind_json TEXT NOT NULL CHECK (json_valid(kind_json)),
    by_user TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('running', 'succeeded', 'failed', 'stopped', 'interrupted'))
) STRICT;

CREATE INDEX runs_by_start ON runs (started_at);

CREATE TABLE run_steps (
    run_id TEXT NOT NULL REFERENCES runs (run_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL CHECK (seq BETWEEN 0 AND 249),
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 250),
    outcome_json TEXT NOT NULL CHECK (json_valid(outcome_json)),
    job_id TEXT,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (run_id, seq),
    UNIQUE (run_id, sysid)
) STRICT;
