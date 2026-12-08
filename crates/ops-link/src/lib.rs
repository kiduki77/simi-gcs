//! MAVLink links for the realtime core. Each link runs as one tokio task that owns its transport,
//! keeps itself known to the vehicles, and reports frames, link phase, and per-vehicle route
//! liveness. The link manager owns every link, picks each vehicle's route, and is the only way a
//! frame reaches a vehicle.

mod ack;
pub mod beacon;
mod codec;
mod identity;
pub mod link_task;
pub mod manager;
mod params;
mod route_expiry;
mod routes;
pub mod signing;
pub mod transport;

pub use ack::ACK_TIMEOUT;
pub use beacon::{
    AGREEING_BEACONS, BEACON_PORT, Beacon, BeaconConfig, REPLACE_AFTER_SILENCE, listen_beacons,
};
pub use link_task::{
    FIRST_HEARTBEAT_TIMEOUT, HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT, LINK_TASK_COMMANDS,
    LINK_TASK_COMPONENT_ID, LinkConfig, LinkEvent, LinkHandle, QueueError, STREAM_REQUEST_INTERVAL,
    StreamRate, spawn_link,
};
pub use manager::{
    DiscoveryInput, LinkManager, ManagerConfig, MissionTransaction, VehicleLink, VehicleLinks,
};
pub use params::PARAM_TIMEOUT;
pub use signing::{SIGNING_PENDING, SigningPhase};
pub use transport::{
    Connect, Destination, EndpointConnector, EndpointTransport, Inbound, Transport,
};
