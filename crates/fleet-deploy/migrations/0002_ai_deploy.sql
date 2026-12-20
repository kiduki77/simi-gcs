-- AI model deploy (G5-26). A running job whose vehicle has prepared the
-- model but must not switch to it yet says why here. Writing it is not a
-- state change, so it adds no job_events row.

ALTER TABLE jobs ADD COLUMN activation_hold TEXT
    CHECK (activation_hold IN ('armed', 'armed_unknown', 'stale', 'link_lost', 'thermal_high'))
    CHECK (activation_hold IS NULL OR state = 'running');

-- One draft per admin and deploy kind. body is the kind's draft as JSON.
CREATE TABLE drafts (
    owner_id INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('ai_model')),
    body TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (owner_id, kind)
) STRICT;
