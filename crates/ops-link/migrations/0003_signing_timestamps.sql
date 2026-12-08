-- The newest accepted MAVLink signing timestamp of each stream heard on a link, by the link's
-- endpoint, so a frame recorded before a restart is still a replay after it.
CREATE TABLE signing_timestamps (
    endpoint_json TEXT NOT NULL,
    link_id INTEGER NOT NULL CHECK (link_id BETWEEN 0 AND 255),
    system INTEGER NOT NULL CHECK (system BETWEEN 0 AND 255),
    component INTEGER NOT NULL CHECK (component BETWEEN 0 AND 255),
    timestamp INTEGER NOT NULL CHECK (timestamp >= 0),
    PRIMARY KEY (endpoint_json, link_id, system, component)
) STRICT;
