-- Reshoot requests (G4-34, MIS-48) and the operator's one decision on each. A request moves
-- received -> planned -> approved | rejected, never back. `body_json` is the request as parsed.
-- An approval and the mission it stored commit together; `missions.source_request` names the
-- request a stored reshoot mission came from and is set only by that approval. Times are Unix
-- milliseconds.
CREATE TABLE reshoot_requests (
    id TEXT PRIMARY KEY,
    world TEXT,
    round INTEGER NOT NULL,
    received_at INTEGER NOT NULL,
    source TEXT NOT NULL,
    body_json TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('received', 'planned', 'approved', 'rejected'))
) STRICT;

CREATE TABLE reshoot_approvals (
    request TEXT PRIMARY KEY REFERENCES reshoot_requests (id),
    operator TEXT NOT NULL,
    at INTEGER NOT NULL,
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 250),
    accepted_json TEXT NOT NULL,
    permit_json TEXT,
    note TEXT,
    mission_key TEXT NOT NULL REFERENCES missions (key),
    revision INTEGER NOT NULL CHECK (revision >= 1)
) STRICT;

ALTER TABLE missions ADD COLUMN source_request TEXT REFERENCES reshoot_requests (id);
