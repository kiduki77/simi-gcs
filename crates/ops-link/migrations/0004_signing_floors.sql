-- Signing replay floors are per vehicle, not per link: a frame accepted on one link must stay a
-- replay on every other, and after a restart. The stream key names the vehicle's system.
DROP TABLE signing_timestamps;

CREATE TABLE signing_floors (
    link_id INTEGER NOT NULL CHECK (link_id BETWEEN 0 AND 255),
    system INTEGER NOT NULL CHECK (system BETWEEN 0 AND 255),
    component INTEGER NOT NULL CHECK (component BETWEEN 0 AND 255),
    timestamp INTEGER NOT NULL CHECK (timestamp >= 0),
    PRIMARY KEY (link_id, system, component)
) STRICT;

-- The newest accepted signed beacon of each vehicle (spec A-25).
CREATE TABLE beacon_floors (
    sysid INTEGER PRIMARY KEY CHECK (sysid BETWEEN 1 AND 250),
    timestamp INTEGER NOT NULL CHECK (timestamp >= 0)
) STRICT;
