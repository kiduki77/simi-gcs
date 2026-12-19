-- When a mission clear (G4-11) was ACCEPTED after the upload. NULL while the mission may still be
-- on board. A clear marks every unmarked row of the vehicle and never deletes one.
ALTER TABLE mission_uploads ADD COLUMN cleared_at_ms INTEGER;
