-- Mission templates (G4-30, MIS-45): runs of commands saved with a reference point, inserted
-- into plans at another point. Separate from the library's missions. `steps_json` is the
-- `Vec<PlanStep>` and `anchor` the `PlanPoint`, both as JSON. A template has only its current
-- revision; deleting removes the row. Times are Unix milliseconds.
CREATE TABLE mission_templates (
    key TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    steps_json TEXT NOT NULL,
    anchor TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    updated_by TEXT NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
