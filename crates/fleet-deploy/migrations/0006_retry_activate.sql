-- A second attempt of one vehicle in its rollout, and an admin's request to switch one prepared
-- job of a paused rollout (G8-08). A retry is a new row naming the attempt it replaces, so
-- `UNIQUE (rollout_id, sysid)` goes and the table is rebuilt with every column, check and index
-- of 0001-0005. `job_events` and `tickets` reference `jobs`, so they are rebuilt too. Rows keep
-- their rowid: insert order tells which of two jobs of a vehicle is newer.

CREATE TABLE jobs_new (
    id TEXT PRIMARY KEY,
    rollout_id TEXT NOT NULL REFERENCES rollouts (id),
    kind TEXT NOT NULL,
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 255),
    wave INTEGER NOT NULL CHECK (wave >= 0),
    position INTEGER NOT NULL,
    target TEXT NOT NULL,
    payload TEXT NOT NULL,
    artifacts TEXT NOT NULL,
    base_url TEXT,
    state TEXT NOT NULL CHECK (state IN (
        'queued', 'dispatching', 'running',
        'succeeded', 'failed', 'canceled', 'abandoned', 'lost'
    )),
    hold_reason TEXT CHECK (hold_reason IN (
        'armed', 'armed_unknown', 'stale', 'link_lost', 'transfer_unavailable'
    )),
    holds_slot INTEGER NOT NULL DEFAULT 0 CHECK (holds_slot IN (0, 1)),
    word TEXT,
    reason TEXT,
    detail TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    finished_at INTEGER,
    activation_hold TEXT
        CHECK (activation_hold IN ('armed', 'armed_unknown', 'stale', 'link_lost', 'thermal_high'))
        CHECK (activation_hold IS NULL OR state = 'running'),
    cancel_request TEXT
        CHECK (cancel_request IN ('pending', 'confirmed', 'too_late', 'unsent'))
        CHECK (cancel_request IS NULL OR state <> 'queued'),
    abandon_note TEXT
        CHECK (abandon_note IS NULL OR (length(abandon_note) BETWEEN 1 AND 500 AND state = 'abandoned')),
    -- The attempt this job retries, in the same rollout.
    retry_of TEXT REFERENCES jobs_new (id),
    -- The vehicle prepared the change and waits for the switch.
    staged INTEGER NOT NULL DEFAULT 0 CHECK (staged IN (0, 1)) CHECK (staged = 0 OR state = 'running'),
    -- An admin asked to switch this job although its rollout is paused. Any pause clears it.
    activate_requested_at INTEGER CHECK (activate_requested_at IS NULL OR state = 'running'),
    CHECK (hold_reason IS NULL OR state = 'queued'),
    CHECK ((finished_at IS NULL) = (state IN ('queued', 'dispatching', 'running')))
) STRICT;

INSERT INTO jobs_new (rowid, id, rollout_id, kind, sysid, wave, position, target, payload,
    artifacts, base_url, state, hold_reason, holds_slot, word, reason, detail, created_at,
    updated_at, finished_at, activation_hold, cancel_request, abandon_note)
SELECT rowid, id, rollout_id, kind, sysid, wave, position, target, payload, artifacts, base_url,
    state, hold_reason, holds_slot, word, reason, detail, created_at, updated_at, finished_at,
    activation_hold, cancel_request, abandon_note
FROM jobs ORDER BY rowid;

CREATE TABLE job_events_new (
    id INTEGER PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs_new (id),
    sysid INTEGER NOT NULL,
    at INTEGER NOT NULL,
    from_state TEXT,
    to_state TEXT NOT NULL,
    word TEXT,
    reason TEXT
) STRICT;
INSERT INTO job_events_new (id, job_id, sysid, at, from_state, to_state, word, reason)
SELECT id, job_id, sysid, at, from_state, to_state, word, reason FROM job_events;

CREATE TABLE tickets_new (
    sha256 TEXT PRIMARY KEY CHECK (length(sha256) = 64),
    job_id TEXT NOT NULL REFERENCES jobs_new (id),
    issued_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT;
INSERT INTO tickets_new (sha256, job_id, issued_at, expires_at)
SELECT sha256, job_id, issued_at, expires_at FROM tickets;

DROP TABLE tickets;
DROP TABLE job_events;
DROP TABLE jobs;
ALTER TABLE jobs_new RENAME TO jobs;
ALTER TABLE job_events_new RENAME TO job_events;
ALTER TABLE tickets_new RENAME TO tickets;

-- A vehicle runs at most one unfinished job, whatever its kind.
CREATE UNIQUE INDEX jobs_one_open_per_vehicle ON jobs (sysid)
    WHERE state IN ('queued', 'dispatching', 'running');
CREATE INDEX jobs_by_rollout ON jobs (rollout_id, position);
CREATE INDEX jobs_cancel_pending ON jobs (id) WHERE cancel_request = 'pending';
-- An attempt is retried at most once.
CREATE UNIQUE INDEX jobs_retry_of ON jobs (retry_of) WHERE retry_of IS NOT NULL;
CREATE INDEX job_events_by_job ON job_events (job_id, id);
CREATE INDEX tickets_by_job ON tickets (job_id);
