-- One row per first-run step an admin has finished. Reset deletes them all; the wizard is
-- complete while the `done` row exists.
CREATE TABLE first_run_steps (
    step TEXT PRIMARY KEY,
    done_at INTEGER NOT NULL,
    done_by TEXT NOT NULL
) STRICT;
