-- Where a vehicle comes from. Both NULL for a real vehicle. A sim vehicle
-- names the Studio that attached it and the run. A sim row lives only while
-- its Studio keeps it attached: the GCS forgets sim rows and their devices
-- when it starts.
ALTER TABLE registry_vehicles ADD COLUMN sim_studio TEXT;
ALTER TABLE registry_vehicles ADD COLUMN sim_run_id TEXT;
