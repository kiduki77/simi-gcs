-- Auto retrieval after landing and the release of a sortie's originals on the companion (spec
-- REC-19, REC-20). A job a person started, widened or cancelled stays `manual`.
ALTER TABLE retrieval_jobs ADD COLUMN trigger TEXT NOT NULL DEFAULT 'manual'
    CHECK (trigger IN ('manual', 'landing'));

-- One row per release attempt. A row is written at most twice after its insert: one outcome while
-- it is `pending`, or `pending -> unknown` by the next intent of the key or by a restart. An
-- `unknown` row is never rewritten. Rows are never pruned.
CREATE TABLE sortie_releases (
    id INTEGER PRIMARY KEY,
    device_id TEXT NOT NULL,
    sortie_id TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK (generation >= 1),
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 250),
    state TEXT NOT NULL CHECK (state IN ('pending', 'released', 'unknown', 'refused')),
    reason TEXT CHECK (reason IN ('gcs_restarted', 'outcome_unsaved', 'answer_lost',
        'answer_invalid', 'unconfirmed', 'vehicle_still_lists', 'newer_generation', 'log_pending',
        'not_on_vehicle', 'released_elsewhere', 'not_paired', 'vehicle_armed')),
    vehicle_reason TEXT CHECK (vehicle_reason IN ('released_by_gcs', 'disk_floor', 'unknown')),
    vehicle_generation INTEGER,
    file_count INTEGER NOT NULL CHECK (file_count >= 0),
    total_bytes INTEGER NOT NULL CHECK (total_bytes >= 0),
    attempt INTEGER NOT NULL CHECK (attempt >= 1),
    requested_by TEXT NOT NULL,
    requested_at_ms INTEGER NOT NULL,
    answered_at_ms INTEGER
);

-- At most one attempt in flight per sortie.
CREATE UNIQUE INDEX sortie_releases_pending ON sortie_releases (device_id, sortie_id)
    WHERE state = 'pending';
-- At most one release recorded per generation.
CREATE UNIQUE INDEX sortie_releases_done ON sortie_releases (device_id, sortie_id, generation)
    WHERE state = 'released';
