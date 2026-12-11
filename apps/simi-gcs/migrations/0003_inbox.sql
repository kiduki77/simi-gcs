-- One row per notice a user marked read. Notices themselves are derived from
-- gcs_events at read time, so only the read marks are kept. A row goes with
-- its user and its event, so a reused user id starts with nothing read.
CREATE TABLE inbox (
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    event_id INTEGER NOT NULL REFERENCES gcs_events (id) ON DELETE CASCADE,
    read_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, event_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX inbox_event ON inbox (event_id);
