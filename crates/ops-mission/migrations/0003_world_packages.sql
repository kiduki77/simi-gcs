-- World packages imported for mission planning (spec MIS-29, G4-06). One row per package whose
-- every embedded artifact matched its sha256. Its files sit in var/world-packages/<id>/. The
-- manifest is kept as received, so external artifacts keep their hash and size, and licenses
-- stay readable for review. Times are Unix milliseconds.
CREATE TABLE world_packages (
    id TEXT PRIMARY KEY,
    world_id TEXT NOT NULL,
    world_version INTEGER NOT NULL,
    manifest TEXT NOT NULL,
    imported_by TEXT NOT NULL,
    imported_at INTEGER NOT NULL
) STRICT;
