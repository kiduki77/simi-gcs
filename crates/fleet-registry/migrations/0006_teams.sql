-- Vehicle teams (spec FLT-09). Names are unique ignoring case. Times are Unix milliseconds.
CREATE TABLE teams (
    id TEXT PRIMARY KEY CHECK (length(id) = 36),
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    color TEXT NOT NULL
        CHECK (color IN ('blue', 'emerald', 'purple', 'orange', 'pink', 'cyan', 'yellow', 'red')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

-- A vehicle is in at most one team. Deleting a vehicle deletes its row here first; the foreign
-- key without a cascade makes a delete that forgets it fail instead of leaving a member behind.
CREATE TABLE team_members (
    sysid INTEGER PRIMARY KEY REFERENCES registry_vehicles (sysid),
    team_id TEXT NOT NULL REFERENCES teams (id) ON DELETE CASCADE
) STRICT;

CREATE INDEX team_members_team ON team_members (team_id);
