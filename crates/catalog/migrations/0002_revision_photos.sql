-- Each revision names its photo, so a PartRef also resolves to the photo it
-- was made with, and photos are kept once by content. Before this migration
-- only the shipped catalog was ever stored, and seeding writes it again at
-- the next start, so the old tables are dropped rather than converted.
DROP TABLE catalog_photos;
DROP TABLE catalog_parts;

CREATE TABLE catalog_photos (
    sha256 TEXT PRIMARY KEY,
    content_type TEXT NOT NULL,
    bytes BLOB NOT NULL
) STRICT;

-- One row per revision of a part. A changed entry adds a revision; none is
-- ever updated or deleted, so a PartRef always resolves.
CREATE TABLE catalog_parts (
    id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    kind TEXT NOT NULL,
    -- The PartEntry as canonical JSON.
    entry TEXT NOT NULL,
    -- The entry's content hash, hex. Equal hashes are equal content.
    entry_sha256 TEXT NOT NULL,
    -- The entry's photo_sha256.
    photo_sha256 TEXT REFERENCES catalog_photos (sha256),
    -- Who wrote the revision. Seeding adds a shipped revision only over a
    -- shipped latest revision, so an admin import wins over a newer binary.
    origin TEXT NOT NULL CHECK (origin IN ('shipped', 'imported')),
    PRIMARY KEY (id, revision)
) STRICT;

CREATE INDEX catalog_parts_kind ON catalog_parts (kind);

-- The entry hash of every part the running binary ships, replaced at each
-- seeding. A hash no revision of its part has is a shipped update held back
-- behind an imported revision.
CREATE TABLE catalog_shipped (
    id TEXT PRIMARY KEY,
    entry_sha256 TEXT NOT NULL
) STRICT;
