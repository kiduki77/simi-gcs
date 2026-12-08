-- id_hash is the hex SHA-256 of the cookie value; the value itself is never stored.
-- created_at and last_seen are Unix milliseconds, so lifetimes compare as integers.
CREATE TABLE sessions (
    id_hash TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1))
) STRICT;

CREATE INDEX sessions_user_id ON sessions (user_id);
