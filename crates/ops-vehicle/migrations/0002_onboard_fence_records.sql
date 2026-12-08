-- The fence each vehicle was last verified to hold (spec OPS-17). A row
-- exists only after the GCS read the fence back and its hash matched.
-- fences_json is the array of fence names uploaded, by name. set_hash is
-- the SHA-256 of the fence items as the flight controller stores them, in
-- hex. verified_at is Unix milliseconds.
CREATE TABLE onboard_fence_records (
    sysid INTEGER PRIMARY KEY CHECK (sysid BETWEEN 1 AND 250),
    fences_json TEXT NOT NULL,
    set_hash TEXT NOT NULL CHECK (length(set_hash) = 64),
    action TEXT NOT NULL CHECK (action IN ('report', 'rtl', 'land', 'brake')),
    verified_at INTEGER NOT NULL,
    verified_by TEXT NOT NULL
) STRICT;
