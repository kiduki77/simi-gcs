-- One row per registered vehicle. Times are Unix milliseconds. Names are
-- unique ignoring case, so an operator never sees two vehicles by one name.
CREATE TABLE registry_vehicles (
    sysid INTEGER PRIMARY KEY CHECK (sysid BETWEEN 1 AND 250),
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    color TEXT NOT NULL
        CHECK (color IN ('blue', 'emerald', 'purple', 'orange', 'pink', 'cyan', 'yellow', 'red')),
    visible INTEGER NOT NULL CHECK (visible IN (0, 1)),
    notes TEXT NOT NULL,
    registered_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
