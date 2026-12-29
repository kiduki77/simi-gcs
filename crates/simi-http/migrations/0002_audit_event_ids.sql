-- Ids are never given twice (#137). An audit id goes out as the API's id and cursor, and backups
-- take rows above a watermark. Retention may delete the newest row, and SQLite would give its id
-- to the next row, which a later backup would then skip. SQLite cannot add AUTOINCREMENT to a
-- column, so the table is rebuilt; no foreign key, view or trigger names `audit_events`, so the
-- rename repoints nothing. The copy carries the largest id into `sqlite_sequence`.
ALTER TABLE audit_events RENAME TO audit_events_0001;
CREATE TABLE audit_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    actor TEXT NOT NULL,
    kind TEXT NOT NULL,
    target TEXT NOT NULL,
    params_json TEXT NOT NULL CHECK (json_valid(params_json)),
    result TEXT NOT NULL CHECK (result IN ('result_unknown', 'accepted', 'rejected'))
) STRICT;
INSERT INTO audit_events (id, at, actor, kind, target, params_json, result)
    SELECT id, at, actor, kind, target, params_json, result FROM audit_events_0001;
DROP TABLE audit_events_0001;
CREATE INDEX audit_events_at ON audit_events (at);
