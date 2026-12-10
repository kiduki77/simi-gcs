-- Job ids are never given twice (#127). A finished job's id goes out in the app stream, in audit
-- rows and to clients, and prune deletes finished rows, so the table keeps the largest id it ever
-- gave. SQLite cannot add AUTOINCREMENT to a column, so the table is rebuilt. This assumes no
-- foreign key, view or trigger names `retrieval_jobs`, because the rename would repoint it at the
-- old table.
ALTER TABLE retrieval_jobs RENAME TO retrieval_jobs_0006;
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
    trigger TEXT NOT NULL DEFAULT 'manual' CHECK (trigger IN ('manual', 'landing'))
);
INSERT INTO retrieval_jobs (id, device_id, sortie_id, sysid, generation, origin, armed_at_ms,
    disarmed_at_ms, end_reason, holding, files_json, total_bytes, received_bytes, state, reason,
    created_at_ms, updated_at_ms, trigger)
SELECT id, device_id, sortie_id, sysid, generation, origin, armed_at_ms, disarmed_at_ms,
    end_reason, holding, files_json, total_bytes, received_bytes, state, reason, created_at_ms,
    updated_at_ms, trigger FROM retrieval_jobs_0006;
DROP TABLE retrieval_jobs_0006;
CREATE UNIQUE INDEX retrieval_jobs_open ON retrieval_jobs (device_id, sortie_id)
    WHERE state IN ('running', 'paused_armed', 'interrupted', 'failed');
CREATE INDEX retrieval_jobs_by_sysid ON retrieval_jobs (sysid, id);
