-- One row per retention run (spec PLT-24). A run left `running` by a process that stopped becomes
-- `interrupted` at the next start. A tick whose newest row is `deferred` updates that row instead
-- of inserting one, so one deferral episode is one row. The newest 100 rows are kept.
CREATE TABLE retention_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    trigger TEXT NOT NULL CHECK (trigger IN ('schedule', 'person')),
    actor TEXT,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    outcome TEXT NOT NULL
        CHECK (outcome IN ('running', 'done', 'deferred', 'failed', 'interrupted')),
    deferred_reason TEXT
        CHECK (deferred_reason IN ('backup_missing', 'backup_due', 'backup_in_future',
            'backup_running')),
    attempts INTEGER NOT NULL DEFAULT 1 CHECK (attempts >= 1),
    -- [{"class", "rows", "skipped", "cutoff_ms"}], updated by every batch transaction.
    deleted_json TEXT NOT NULL CHECK (json_valid(deleted_json))
);
