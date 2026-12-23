-- G6-20. The field analyser fetches the photos of a landed world capture under its own trigger,
-- so `retrieval_jobs.trigger` accepts `field_analysis`. SQLite cannot change a CHECK, so the table
-- is rebuilt as 0007 did. Ids are never given twice (#127): the rows keep their ids and the new
-- table's sequence starts from the old one's, which covers pruned ids. No foreign key, view or
-- trigger names `retrieval_jobs` (0008 to 0010 checked).
ALTER TABLE retrieval_jobs RENAME TO retrieval_jobs_0010;
CREATE TABLE retrieval_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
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
    updated_at_ms INTEGER NOT NULL,
    trigger TEXT NOT NULL DEFAULT 'manual'
        CHECK (trigger IN ('manual', 'landing', 'field_analysis'))
);
INSERT INTO retrieval_jobs (id, device_id, sortie_id, sysid, generation, origin, armed_at_ms,
    disarmed_at_ms, end_reason, holding, files_json, total_bytes, received_bytes, state, reason,
    created_at_ms, updated_at_ms, trigger)
SELECT id, device_id, sortie_id, sysid, generation, origin, armed_at_ms, disarmed_at_ms,
    end_reason, holding, files_json, total_bytes, received_bytes, state, reason, created_at_ms,
    updated_at_ms, trigger FROM retrieval_jobs_0010;
INSERT INTO sqlite_sequence (name, seq)
SELECT 'retrieval_jobs', 0 WHERE NOT EXISTS
    (SELECT 1 FROM sqlite_sequence WHERE name = 'retrieval_jobs');
UPDATE sqlite_sequence SET seq = MAX(seq, IFNULL(
    (SELECT seq FROM sqlite_sequence WHERE name = 'retrieval_jobs_0010'), 0))
    WHERE name = 'retrieval_jobs';
DROP TABLE retrieval_jobs_0010;
CREATE UNIQUE INDEX retrieval_jobs_open ON retrieval_jobs (device_id, sortie_id)
    WHERE state IN ('running', 'paused_armed', 'interrupted', 'failed');
CREATE INDEX retrieval_jobs_by_sysid ON retrieval_jobs (sysid, id);

-- One analysis of one or more sorties of a world capture. The JSON columns hold the ops-records
-- types the routes show; `map_json` is at most 8 MiB.
CREATE TABLE field_analyses (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    group_key TEXT NOT NULL,
    trigger TEXT NOT NULL CHECK (trigger IN ('auto', 'manual')),
    mode TEXT NOT NULL CHECK (mode IN ('full', 'throttled')),
    machine TEXT NOT NULL CHECK (machine IN ('gpu', 'cpu')),
    state TEXT NOT NULL CHECK (state IN ('retrieving_photos', 'queued', 'deferred', 'geometry',
        'preview_sfm', 'predictor', 'planned', 'not_analysable', 'interrupted', 'abandoned')),
    reason_json TEXT,
    stages_json TEXT NOT NULL,
    map_json TEXT CHECK (map_json IS NULL OR length(map_json) <= 8388608),
    notes_json TEXT NOT NULL,
    blockers_json TEXT NOT NULL,
    budget_s INTEGER NOT NULL CHECK (budget_s BETWEEN 60 AND 3600),
    request_id TEXT,
    request_json TEXT,
    intake TEXT CHECK (intake IN ('pending', 'received', 'planned', 'approved', 'rejected',
        'refused')),
    refusal TEXT,
    requeued INTEGER NOT NULL DEFAULT 0 CHECK (requeued IN (0, 1)),
    created_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER
);
CREATE INDEX field_analyses_by_group ON field_analyses (group_key, id);

CREATE TABLE field_analysis_sorties (
    analysis_id INTEGER NOT NULL REFERENCES field_analyses (id) ON DELETE CASCADE,
    device_id TEXT NOT NULL,
    sortie_id TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK (generation >= 1),
    PRIMARY KEY (analysis_id, device_id, sortie_id)
) WITHOUT ROWID;
CREATE INDEX field_analysis_sorties_by_sortie
    ON field_analysis_sorties (device_id, sortie_id, analysis_id);
