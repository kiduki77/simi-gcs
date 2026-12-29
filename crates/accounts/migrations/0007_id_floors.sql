-- Ids are never given twice (#137). A deleted user's or signup request's id has gone out, in URLs,
-- audit targets, deploy drafts and assistant cards, so a new row must not take it. SQLite gives the
-- largest live id plus one. Adding AUTOINCREMENT means rebuilding the table, and dropping the old
-- `users` would cascade-delete the sessions, preferences and inbox rows that reference it. Instead
-- each table keeps the largest id a deleted row had, and an insert takes one past both it and the
-- largest live id.

CREATE TABLE users_id_floor (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_id INTEGER NOT NULL CHECK (last_id >= 0)
) STRICT;
INSERT INTO users_id_floor (id, last_id) VALUES (1, 0);
CREATE TRIGGER users_keep_id_floor AFTER DELETE ON users
BEGIN
    UPDATE users_id_floor SET last_id = max(last_id, OLD.id);
END;

CREATE TABLE signup_requests_id_floor (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_id INTEGER NOT NULL CHECK (last_id >= 0)
) STRICT;
INSERT INTO signup_requests_id_floor (id, last_id) VALUES (1, 0);
CREATE TRIGGER signup_requests_keep_id_floor AFTER DELETE ON signup_requests
BEGIN
    UPDATE signup_requests_id_floor SET last_id = max(last_id, OLD.id);
END;
