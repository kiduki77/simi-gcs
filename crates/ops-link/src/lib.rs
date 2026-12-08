//! MAVLink links for the realtime core. Each link runs as one tokio task that owns its transport,
//! keeps itself known to the vehicles, and reports frames, link phase, and per-vehicle route
//! liveness to the link manager.

pub mod link_task;
mod route_expiry;

pub use link_task::{
    Connect, EndpointConnector, EndpointTransport, FIRST_HEARTBEAT_TIMEOUT, GCS_COMPONENT_ID,
    GCS_SYSTEM_ID, HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT, Inbound, LinkEvent, LinkHandle,
    QueueError, STREAM_REQUEST_INTERVAL, StreamRate, Transport, spawn_link,
};
