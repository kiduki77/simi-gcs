-- Drone software releases and the keys trusted to sign them (G5-29). A release's
-- bundle is the file `<bundle_sha256>.tar.xz` in `var/drone-releases/`.

CREATE TABLE drone_releases (
    version TEXT PRIMARY KEY,
    build_sha TEXT,
    contracts TEXT NOT NULL,
    bundle_sha256 TEXT NOT NULL UNIQUE CHECK (length(bundle_sha256) = 64),
    bundle_size INTEGER NOT NULL CHECK (bundle_size > 0),
    key_id TEXT NOT NULL,
    key_fingerprint TEXT NOT NULL,
    filename TEXT,
    uploaded_by TEXT NOT NULL,
    uploaded_at INTEGER NOT NULL
) STRICT;

CREATE TABLE drone_release_keys (
    key_id TEXT PRIMARY KEY,
    public_key TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    added_by TEXT NOT NULL,
    added_at INTEGER NOT NULL
) STRICT;
