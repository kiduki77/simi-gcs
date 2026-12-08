-- Site and RTK profiles. Times are Unix milliseconds. Names are unique
-- ignoring case. Caster passwords are not here: they live in
-- var/gcs-secrets.json under secret://rtk/<id>.
CREATE TABLE rtk_profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    caster TEXT NOT NULL,
    port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
    mountpoint TEXT NOT NULL,
    username TEXT NOT NULL,
    description TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

-- No ON DELETE action: deleting a profile that something uses must name the
-- users and say where they go, never drop the reference silently.
CREATE TABLE site_profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    rtk_required INTEGER NOT NULL CHECK (rtk_required IN (0, 1)),
    rtk_profile TEXT REFERENCES rtk_profiles (id),
    video_enabled INTEGER NOT NULL CHECK (video_enabled IN (0, 1)),
    video_record INTEGER NOT NULL CHECK (video_record IN (0, 1)),
    vehicle_naming TEXT NOT NULL,
    notes TEXT NOT NULL,
    is_default INTEGER NOT NULL CHECK (is_default IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX site_profiles_one_default ON site_profiles (is_default) WHERE is_default = 1;

-- The site each vehicle works at. A vehicle with no row has no site.
CREATE TABLE vehicle_sites (
    sysid INTEGER PRIMARY KEY CHECK (sysid BETWEEN 1 AND 250),
    site_profile TEXT NOT NULL REFERENCES site_profiles (id)
) STRICT;
