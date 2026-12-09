-- Which providers the admin turned on. A provider with no row is off.
CREATE TABLE assistant_providers (
    provider TEXT PRIMARY KEY CHECK (provider IN ('claude_code', 'codex')),
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1))
) STRICT;

-- The provider and model each kind of task goes to. A task with no row uses
-- the default route. model NULL is the provider's own default model.
CREATE TABLE assistant_routes (
    task TEXT PRIMARY KEY CHECK (task IN ('lookup', 'explain', 'summary', 'image')),
    provider TEXT NOT NULL CHECK (provider IN ('claude_code', 'codex')),
    model TEXT,
    tools INTEGER NOT NULL CHECK (tools IN (0, 1))
) STRICT;
