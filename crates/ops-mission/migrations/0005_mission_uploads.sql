-- Missions uploaded to vehicles (G4-09). A row is written `sending`, with the wire items, before
-- the transfer starts, and gets its outcome after it. A row still `sending` at start belongs to a
-- run that ended mid-transfer and becomes `interrupted`.
CREATE TABLE mission_uploads (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 255),
    library_key TEXT NOT NULL,
    revision INTEGER NOT NULL,
    lane_id TEXT,
    actor TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    outcome TEXT NOT NULL CHECK (outcome IN ('sending', 'uploaded', 'failed', 'interrupted')),
    failure_json TEXT,
    record_json TEXT,
    wire_json TEXT NOT NULL
) STRICT;

CREATE INDEX mission_uploads_by_vehicle ON mission_uploads (sysid, id DESC);
