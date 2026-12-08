-- Who an account belongs to, as the signup form asked. The first admin has
-- empty values.
ALTER TABLE users ADD COLUMN name TEXT NOT NULL DEFAULT '';
ALTER TABLE users ADD COLUMN organization TEXT NOT NULL DEFAULT '';
ALTER TABLE users ADD COLUMN contact TEXT NOT NULL DEFAULT '';

-- A request waits here until an admin approves it into `users` or rejects
-- it; either way the row goes. A new request replaces a pending one for the
-- same name, at most 200 wait, and a request older than 30 days is dropped.
-- Approval checks `users`, so a request cannot be used to learn a name.
CREATE TABLE signup_requests (
    id INTEGER PRIMARY KEY,
    username TEXT NOT NULL COLLATE NOCASE,
    password_hash TEXT NOT NULL,
    name TEXT NOT NULL,
    organization TEXT NOT NULL,
    contact TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;
