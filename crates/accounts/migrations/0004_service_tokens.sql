-- hash is the hex SHA-256 of the bearer value; the value itself is never stored.
-- peer_fingerprint is the hex SHA-256 of the certificate the paired Studio
-- presents on the studio-link TLS listener; the token works only over it.
-- Times are Unix milliseconds.
CREATE TABLE service_tokens (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    hash TEXT NOT NULL UNIQUE,
    scope TEXT NOT NULL CHECK (scope IN ('sim_attach')),
    peer_fingerprint TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER,
    revoked_at INTEGER
) STRICT;

CREATE UNIQUE INDEX service_tokens_live_name ON service_tokens (name) WHERE revoked_at IS NULL;
