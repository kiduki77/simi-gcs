-- The deploy engine (G5-24). Times are Unix milliseconds. JSON columns hold
-- the engine's serde shapes: strategy a Strategy, target a TransferTarget,
-- artifacts an array of Artifact, payload whatever the job's kind wrote.

CREATE TABLE rollouts (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    strategy TEXT NOT NULL,
    max_concurrent INTEGER NOT NULL CHECK (max_concurrent >= 1),
    max_failures INTEGER NOT NULL CHECK (max_failures >= 0),
    scheduled_at INTEGER,
    -- Jobs in waves up to this one may be sent.
    released_wave INTEGER NOT NULL DEFAULT 0,
    -- Failures an admin accepted by resuming. The cap counts the rest.
    failures_acknowledged INTEGER NOT NULL DEFAULT 0,
    halted_at INTEGER,
    halt_reason TEXT CHECK (halt_reason IN ('failure_cap', 'canary_failed')),
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    CHECK ((halted_at IS NULL) = (halt_reason IS NULL))
) STRICT;

CREATE TABLE jobs (
    id TEXT PRIMARY KEY,
    rollout_id TEXT NOT NULL REFERENCES rollouts (id),
    kind TEXT NOT NULL,
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 255),
    wave INTEGER NOT NULL CHECK (wave >= 0),
    -- Order within the rollout, as the request listed the targets.
    position INTEGER NOT NULL,
    target TEXT NOT NULL,
    payload TEXT NOT NULL,
    artifacts TEXT NOT NULL,
    -- Fixed at the first dispatch, so a resend carries the same request.
    base_url TEXT,
    state TEXT NOT NULL CHECK (state IN (
        'queued', 'dispatching', 'running',
        'succeeded', 'failed', 'canceled', 'abandoned', 'lost'
    )),
    hold_reason TEXT CHECK (hold_reason IN (
        'armed', 'armed_unknown', 'stale', 'link_lost', 'transfer_unavailable'
    )),
    holds_slot INTEGER NOT NULL DEFAULT 0 CHECK (holds_slot IN (0, 1)),
    -- The kind's own word for where the job is, and why it ended.
    word TEXT,
    reason TEXT,
    detail TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    finished_at INTEGER,
    UNIQUE (rollout_id, sysid),
    CHECK (hold_reason IS NULL OR state = 'queued'),
    CHECK ((finished_at IS NULL) = (state IN ('queued', 'dispatching', 'running')))
) STRICT;

-- A vehicle runs at most one unfinished job, whatever its kind.
CREATE UNIQUE INDEX jobs_one_open_per_vehicle ON jobs (sysid)
    WHERE state IN ('queued', 'dispatching', 'running');
CREATE INDEX jobs_by_rollout ON jobs (rollout_id, position);

CREATE TABLE job_events (
    id INTEGER PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs (id),
    sysid INTEGER NOT NULL,
    at INTEGER NOT NULL,
    from_state TEXT,
    to_state TEXT NOT NULL,
    word TEXT,
    reason TEXT
) STRICT;
CREATE INDEX job_events_by_job ON job_events (job_id, id);

-- Only the sha256 of a ticket is kept. The ticket itself goes to the vehicle
-- in the dispatch request and nowhere else.
CREATE TABLE tickets (
    sha256 TEXT PRIMARY KEY CHECK (length(sha256) = 64),
    job_id TEXT NOT NULL REFERENCES jobs (id),
    issued_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX tickets_by_job ON tickets (job_id);
