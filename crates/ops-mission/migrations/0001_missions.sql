-- The mission library. `missions` holds each mission's current revision; `mission_revisions`
-- holds every revision, which is never changed once written. Times are Unix milliseconds.
-- deleted_at is set when a mission leaves the list; its revisions stay.
CREATE TABLE missions (
    key TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    folder TEXT,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    plan_json TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    deleted_at INTEGER
) STRICT;

CREATE TABLE mission_revisions (
    key TEXT NOT NULL REFERENCES missions (key),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    plan_json TEXT NOT NULL,
    saved_by TEXT NOT NULL,
    saved_at INTEGER NOT NULL,
    reverted_from INTEGER,
    PRIMARY KEY (key, revision)
) STRICT;
