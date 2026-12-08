-- What the GCS saw happen. at_wall is Unix milliseconds. at_mono is
-- microseconds on the recorder's monotonic clock, counted from the moment
-- it started, so rows of one run keep their order when the wall clock jumps.
-- sysid is NULL for events about the GCS itself, such as events_dropped.
CREATE TABLE gcs_events (
    id INTEGER PRIMARY KEY,
    at_wall INTEGER NOT NULL,
    at_mono INTEGER NOT NULL,
    sysid INTEGER CHECK (sysid BETWEEN 1 AND 250),
    kind TEXT NOT NULL,
    params_json TEXT NOT NULL
) STRICT;

CREATE INDEX gcs_events_at_wall ON gcs_events (at_wall);
