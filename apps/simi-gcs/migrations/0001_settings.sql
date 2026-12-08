-- One row per settings section an admin has saved. A missing row is the section's defaults at
-- version 0.
CREATE TABLE settings (
    section TEXT PRIMARY KEY,
    version INTEGER NOT NULL CHECK (version >= 1),
    doc_json TEXT NOT NULL
) STRICT;
