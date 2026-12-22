-- The operator's AI switch per vehicle and workload (G5-28, DEP-19). The intent is written as
-- pending before the vehicle is asked, so who switched AI stays known when the vehicle is not
-- reached. Only the request that wrote the row may settle it.

CREATE TABLE ai_controls (
    sysid INTEGER NOT NULL CHECK (sysid BETWEEN 1 AND 255),
    workload TEXT NOT NULL,
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    actor TEXT NOT NULL,
    reason TEXT,
    changed_at INTEGER NOT NULL,
    request_id TEXT NOT NULL,
    delivery_state TEXT NOT NULL CHECK (delivery_state IN ('pending', 'applied', 'failed')),
    forced_by_env INTEGER NOT NULL DEFAULT 0 CHECK (forced_by_env IN (0, 1)),
    agent_error TEXT,
    PRIMARY KEY (sysid, workload)
) STRICT;
