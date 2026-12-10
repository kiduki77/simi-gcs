-- Detection work profiles (spec DEP-07) and the profile each vehicle runs (DEP-09). Times are
-- Unix milliseconds. A revision row never changes; editing the body adds one.
CREATE TABLE work_profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    model_sha256 TEXT,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    deleted_at INTEGER
) STRICT;

CREATE TABLE work_profile_revisions (
    profile_id TEXT NOT NULL REFERENCES work_profiles (id),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    body_json TEXT NOT NULL CHECK (json_valid(body_json)),
    note TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (profile_id, revision)
) STRICT;

-- A vehicle with no row has never had a profile. A null profile is a cleared one, kept so the
-- vehicle's last apply job stays findable. The vehicle always gets the latest revision.
CREATE TABLE vehicle_work_profiles (
    sysid INTEGER PRIMARY KEY CHECK (sysid BETWEEN 1 AND 250),
    profile_id TEXT REFERENCES work_profiles (id),
    assigned_by TEXT NOT NULL,
    assigned_at INTEGER NOT NULL,
    rollout_id TEXT
) STRICT;

-- When each apply job last started its push. The 60 s window (plan appendix C-3) counts from it,
-- also after a GCS restart. `job_id` is the deploy job's id.
CREATE TABLE work_profile_pushes (
    job_id TEXT PRIMARY KEY,
    pushed_at INTEGER NOT NULL
) STRICT;
