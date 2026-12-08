-- One row per revision of a part. A changed entry adds a revision; none is
-- ever updated or deleted, so a PartRef always resolves.
CREATE TABLE catalog_parts (
    id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    kind TEXT NOT NULL,
    -- The catalog file entry, as compact JSON with sorted keys.
    entry TEXT NOT NULL,
    -- SHA-256 of entry, hex. Seeding compares it with the shipped entry.
    entry_sha256 TEXT NOT NULL,
    PRIMARY KEY (id, revision)
) STRICT;

CREATE INDEX catalog_parts_kind ON catalog_parts (kind);

-- One photo per part, shared by its revisions.
CREATE TABLE catalog_photos (
    part_id TEXT PRIMARY KEY,
    content_type TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    bytes BLOB NOT NULL
) STRICT;
