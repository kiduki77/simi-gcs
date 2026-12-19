-- The last verify of an upload row (G4-10): the verdict of a finished read of the vehicle's
-- mission compared with this row, with when and by whom. NULL until the row is verified.
ALTER TABLE mission_uploads ADD COLUMN last_verify_json TEXT;
