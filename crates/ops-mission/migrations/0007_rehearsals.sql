-- Rehearsals the paired Studio flew (G4-27, MIS-44). A row is written `running`, with its audit,
-- before Studio is called, and gets its result after. A row still `running` at start belongs to a
-- run that ended mid-rehearsal and becomes `interrupted`. One rehearsal per (library_key,
-- revision, lane_id, sysid) at a time is kept by an in-memory claim, not by an index.
-- `request_json` is the request without fence and zone shapes (names and ids only). Times are
-- Unix milliseconds.
CREATE TABLE rehearsals (
    id TEXT PRIMARY KEY,
    library_key TEXT NOT NULL,
    revision INTEGER NOT NULL,
    lane_id TEXT,
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 255),
    studio TEXT NOT NULL,
    requested_by TEXT NOT NULL,
    requested_at INTEGER NOT NULL,
    finished_at INTEGER,
    status TEXT NOT NULL
        CHECK (status IN ('running', 'passed', 'failed', 'error', 'interrupted')),
    airspace_coverage TEXT NOT NULL CHECK (airspace_coverage IN ('verified', 'unverified')),
    request_json TEXT NOT NULL,
    result_json TEXT
) STRICT;

CREATE INDEX rehearsals_by_key
    ON rehearsals (library_key, revision, lane_id, sysid, requested_at DESC);
