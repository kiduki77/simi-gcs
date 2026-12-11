-- Approval cards (G7-03). A card is drafted by a turn and runs at most once,
-- when its owner approves it.
CREATE TABLE assistant_cards (
    id TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL,
    requests_json TEXT NOT NULL,   -- [{tool, arguments, body}]
    basis_json TEXT NOT NULL,      -- [{tool, call, arguments, source_id, path, value, anchor}]
    basis_hash TEXT NOT NULL,      -- SHA-256 hex over each item's (source_id, path, value, anchor)
    state TEXT NOT NULL CHECK (state IN ('pending','running','done','failed','stale','expired','interrupted')),
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    results_json TEXT              -- CardStep per finished step, rewritten as each ends
) STRICT;
CREATE INDEX assistant_cards_by_user ON assistant_cards (user_id, created_at_ms);
