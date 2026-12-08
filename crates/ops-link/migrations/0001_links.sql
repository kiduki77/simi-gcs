-- The links an operator added. A discovered link is never saved; the manager finds it again.
-- endpoint_json is the transport and its address. created_at is Unix milliseconds.
CREATE TABLE links (
    id INTEGER PRIMARY KEY,
    origin TEXT NOT NULL CHECK (origin IN ('fixed', 'manual', 'registry', 'sim')),
    endpoint_json TEXT NOT NULL UNIQUE,
    role TEXT NOT NULL CHECK (role IN ('primary', 'secondary', 'recovery')),
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;
