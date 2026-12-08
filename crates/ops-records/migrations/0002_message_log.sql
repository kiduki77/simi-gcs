-- One STATUSTEXT line per row, chunks already joined. Times as in
-- gcs_events. severity is MAV_SEVERITY, 0 emergency to 7 debug.
CREATE TABLE message_log (
    id INTEGER PRIMARY KEY,
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 250),
    component INTEGER NOT NULL CHECK (component BETWEEN 0 AND 255),
    severity INTEGER NOT NULL CHECK (severity BETWEEN 0 AND 7),
    text TEXT NOT NULL,
    at_wall INTEGER NOT NULL,
    at_mono INTEGER NOT NULL
) STRICT;

CREATE INDEX message_log_sysid ON message_log (sysid, id);
