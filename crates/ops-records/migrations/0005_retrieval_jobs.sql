-- Sortie retrievals from a vehicle's companion (spec REC-17, REC-18). A job names the generation
-- and the files it fetches, as the vehicle listed them when it started. Its `verified` transition
-- and the sortie's index row are written in one transaction.
CREATE TABLE retrieval_jobs (
    id INTEGER PRIMARY KEY,
    device_id TEXT NOT NULL,
    sortie_id TEXT NOT NULL,
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 250),
    generation INTEGER NOT NULL CHECK (generation >= 1),
    origin TEXT NOT NULL CHECK (origin IN ('real', 'sim')),
    armed_at_ms INTEGER,
    disarmed_at_ms INTEGER,
    end_reason TEXT NOT NULL CHECK (end_reason IN ('disarm', 'disarm_unseen', 'unknown')),
    holding TEXT NOT NULL CHECK (holding IN ('all', 'some')),
    files_json TEXT NOT NULL,
    total_bytes INTEGER NOT NULL CHECK (total_bytes >= 0),
    received_bytes INTEGER NOT NULL DEFAULT 0 CHECK (received_bytes >= 0),
    state TEXT NOT NULL CHECK (state IN ('running', 'paused_armed', 'interrupted', 'failed',
        'verified', 'cancelled', 'superseded')),
    reason TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

-- At most one job a person can still resume per sortie.
CREATE UNIQUE INDEX retrieval_jobs_open ON retrieval_jobs (device_id, sortie_id)
    WHERE state IN ('running', 'paused_armed', 'interrupted', 'failed');
CREATE INDEX retrieval_jobs_by_sysid ON retrieval_jobs (sysid, id);
