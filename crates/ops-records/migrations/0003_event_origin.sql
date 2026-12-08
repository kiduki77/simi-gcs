-- Whether the event is about a real vehicle or a sim vehicle a Studio
-- attached. Sim records are not flight records to keep (spec FLT-07).
ALTER TABLE gcs_events
    ADD COLUMN origin TEXT NOT NULL DEFAULT 'real' CHECK (origin IN ('real', 'sim'));
