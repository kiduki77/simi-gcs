-- MAVLink signing per vehicle (spec FLT-23, FLT-24). Keys are not here: the
-- newest key is in var/gcs-secrets.json under secret://mavlink/vehicle-<sysid>
-- and the one before a rotation under the same name with `.previous`.
-- Versions are the secrets file's version of that entry. Times are Unix
-- milliseconds.
CREATE TABLE vehicle_signing (
    sysid INTEGER PRIMARY KEY CHECK (sysid BETWEEN 1 AND 250),
    key_version INTEGER NOT NULL CHECK (key_version >= 1),
    -- The key the vehicle signed with before a rotation, until it signs with
    -- key_version.
    previous_version INTEGER CHECK (previous_version >= 1),
    -- The newest key version the vehicle was given.
    delivered_version INTEGER CHECK (delivered_version >= 1),
    enforce INTEGER NOT NULL CHECK (enforce IN (0, 1)),
    delivery TEXT NOT NULL CHECK (delivery IN ('companion', 'link')),
    -- The admin a deferred rotation resumes for.
    rotated_by TEXT,
    -- The rotation's run acknowledged that the key may cross a network link
    -- in the clear, so a deferred resume may send it there too.
    link_ack INTEGER NOT NULL DEFAULT 0 CHECK (link_ack IN (0, 1)),
    -- The rotation drops the old key once the vehicle moves.
    compromised INTEGER NOT NULL DEFAULT 0 CHECK (compromised IN (0, 1)),
    updated_at INTEGER NOT NULL
) STRICT;
