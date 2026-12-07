CREATE TABLE audit_events (
    id INTEGER PRIMARY KEY,
    at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    actor TEXT NOT NULL,
    kind TEXT NOT NULL,
    target TEXT NOT NULL,
    params_json TEXT NOT NULL CHECK (json_valid(params_json)),
    result TEXT NOT NULL CHECK (result IN ('result_unknown', 'accepted', 'rejected'))
) STRICT;

CREATE INDEX audit_events_at ON audit_events (at);
