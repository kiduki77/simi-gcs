-- Where a paired Studio takes rehearsals (G4-27): the pairing connection's IP with the port the
-- Studio announced, as a socket address (`127.0.0.1:47443`, `[::1]:47443`). NULL when the Studio
-- announced no port.
ALTER TABLE service_tokens ADD COLUMN studio_addr TEXT;
