-- One row per backup run (spec PLT-20). A row commits as `running` before any file of the run
-- exists. A run left `running` by a process that stopped becomes `interrupted` at the next start,
-- and its files are removed. `file_name` names `var/backups/<file_name>`. The watermarks are the
-- highest ids of the retained tables read from the run's own copy. Rotation deletes a kept file
-- first and sets `pruned_at_ms` second. `missing_at_ms` marks a `done` row whose file was found
-- gone.
CREATE TABLE backup_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    trigger TEXT NOT NULL CHECK (trigger IN ('schedule', 'person')),
    actor TEXT,
    started_at_ms INTEGER NOT NULL,
    snapshot_at_ms INTEGER,
    finished_at_ms INTEGER,
    outcome TEXT NOT NULL CHECK (outcome IN ('running', 'done', 'failed', 'interrupted')),
    error TEXT CHECK (error IN ('maintenance_blocked', 'insufficient_disk_space',
        'identity_unreadable', 'var_file_unreadable', 'copy_failed', 'copy_corrupt',
        'file_write_failed')),
    file_name TEXT,
    bytes INTEGER CHECK (bytes >= 0),
    sha256 TEXT CHECK (length(sha256) = 64),
    includes_sortie_archives INTEGER NOT NULL CHECK (includes_sortie_archives IN (0, 1)),
    sortie_files_missing INTEGER NOT NULL DEFAULT 0 CHECK (sortie_files_missing >= 0),
    gcs_events_max INTEGER,
    message_log_max INTEGER,
    audit_events_max INTEGER,
    pruned_at_ms INTEGER,
    missing_at_ms INTEGER
) STRICT;
