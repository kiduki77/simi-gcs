-- One row per deletion of a held sortie (spec REC-22). Never pruned: it outlives audit retention,
-- and its key makes the sortie person-owned for the landing watcher.
CREATE TABLE sortie_deletions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id TEXT NOT NULL,
    sortie_id TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK (generation >= 1),
    sysid INTEGER CHECK (sysid BETWEEN 1 AND 250),
    origin TEXT NOT NULL CHECK (origin IN ('real', 'sim')),
    file_count INTEGER NOT NULL CHECK (file_count >= 0),
    bytes INTEGER NOT NULL CHECK (bytes >= 0),
    release_state TEXT CHECK (release_state IN ('pending', 'released', 'unknown', 'refused')),
    last_copy_confirmed INTEGER NOT NULL DEFAULT 0 CHECK (last_copy_confirmed IN (0, 1)),
    -- [{"id": job id, "generation": g}] of the open jobs this deletion cancelled.
    cancelled_jobs_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(cancelled_jobs_json)),
    reason TEXT NOT NULL,
    deleted_by TEXT NOT NULL,
    deleted_at_ms INTEGER NOT NULL
);
CREATE INDEX sortie_deletions_key ON sortie_deletions (device_id, sortie_id, id);
