-- Where a vehicle comes from. Both NULL for a real vehicle. A sim vehicle
-- names the Studio that attached it and the run. A sim row lives only while
-- its Studio keeps it attached: the GCS forgets sim rows and sim devices
-- when it starts.
ALTER TABLE registry_vehicles ADD COLUMN sim_studio TEXT;
ALTER TABLE registry_vehicles ADD COLUMN sim_run_id TEXT;
-- 1 for a sim companion a Studio attached. Only these devices are ever
-- forgotten with a sim vehicle.
ALTER TABLE devices ADD COLUMN sim INTEGER NOT NULL DEFAULT 0 CHECK (sim IN (0, 1));
