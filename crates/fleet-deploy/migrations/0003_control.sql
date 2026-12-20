-- Rollout and job control (G5-27). Control is stored intent: a paused or
-- canceled rollout, a cancel asked for one job, and the note an admin closed
-- a job with. The job's own task reads it before every vehicle request.

ALTER TABLE rollouts ADD COLUMN paused_at INTEGER;
ALTER TABLE rollouts ADD COLUMN canceled_at INTEGER;

-- A job with a cancel word is never queued again, so the dispatch never sends it.
ALTER TABLE jobs ADD COLUMN cancel_request TEXT
    CHECK (cancel_request IN ('pending', 'confirmed', 'too_late', 'unsent'))
    CHECK (cancel_request IS NULL OR state <> 'queued');
ALTER TABLE jobs ADD COLUMN abandon_note TEXT
    CHECK (abandon_note IS NULL OR (length(abandon_note) BETWEEN 1 AND 500 AND state = 'abandoned'));

CREATE INDEX rollouts_newest ON rollouts (created_at DESC, id DESC);
CREATE INDEX jobs_cancel_pending ON jobs (id) WHERE cancel_request = 'pending';
