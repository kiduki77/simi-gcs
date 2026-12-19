-- The last verified safety push of each vehicle (G4-22). A push replaces the row with a new id;
-- a push that writes anything deletes it before the first write.
CREATE TABLE mission_safety_verified (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sysid INTEGER NOT NULL UNIQUE CHECK (sysid BETWEEN 1 AND 255),
    firmware TEXT NOT NULL,
    firmware_version TEXT NOT NULL,
    link_epoch INTEGER NOT NULL,
    applied_json TEXT NOT NULL,
    verified_at_ms INTEGER NOT NULL
) STRICT;
