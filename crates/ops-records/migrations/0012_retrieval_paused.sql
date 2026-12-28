-- G8-09. A person pauses a retrieval job (spec REC-18), so `retrieval_jobs.state` accepts `paused`,
-- and a paused job is the sortie's one open job. SQLite cannot change a CHECK, so the table is
-- rebuilt as 0011 did. The rows keep their ids and the new table's sequence starts from the old
-- one's, which covers pruned ids (#127). No foreign key, view or trigger names `retrieval_jobs`.
ALTER TABLE retrieval_jobs RENAME TO retrieval_jobs_0011;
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
    state TEXT NOT NULL CHECK (state IN ('running', 'paused_armed', 'paused', 'interrupted',
        'failed', 'verified', 'cancelled', 'superseded')),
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
    updated_at_ms, trigger FROM retrieval_jobs_0011;
INSERT INTO sqlite_sequence (name, seq)
SELECT 'retrieval_jobs', 0 WHERE NOT EXISTS
    (SELECT 1 FROM sqlite_sequence WHERE name = 'retrieval_jobs');
UPDATE sqlite_sequence SET seq = MAX(seq, IFNULL(
    (SELECT seq FROM sqlite_sequence WHERE name = 'retrieval_jobs_0011'), 0))
    WHERE name = 'retrieval_jobs';
DROP TABLE retrieval_jobs_0011;
CREATE UNIQUE INDEX retrieval_jobs_open ON retrieval_jobs (device_id, sortie_id)
    WHERE state IN ('running', 'paused_armed', 'paused', 'interrupted', 'failed');
CREATE INDEX retrieval_jobs_by_sysid ON retrieval_jobs (sysid, id);
