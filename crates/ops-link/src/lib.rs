//! MAVLink links for the realtime core. Each link runs as one tokio task that owns its transport,
//! keeps itself known to the vehicles, and reports frames, link phase, and per-vehicle route
//! liveness. The link manager owns every link, picks each vehicle's route, and is the only way a
//! frame reaches a vehicle. Mission and fence transfers run on top of it.

mod ack;
pub mod beacon;
mod book;
mod codec;
mod identity;
pub mod link_task;
pub mod manager;
mod mission_tx;
mod params;
mod route_expiry;
mod routes;
mod saved;
pub mod signing;
mod stream;
mod timesync;
pub mod transport;

pub use ack::{ACK_QUARANTINE, ACK_TIMEOUT, RESEND_AFTER};
pub use beacon::{
    AGREEING_BEACONS, BEACON_MIN_GAP, BEACON_PORT, Beacon, DISCOVERED_EXPIRY, MAX_DISCOVERED_LINKS,
    MAX_SYSIDS_PER_DISCOVERED_LINK, REPLACE_AFTER_SILENCE, SignedBeacon, listen_beacons,
};
pub use book::{BookError, LinkBook, VehicleNamer};
pub use identity::{ANSWER_WINDOW, PROBE_EVERY};
pub use link_task::{
    FIRST_HEARTBEAT_TIMEOUT, HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT, LINK_TASK_COMMANDS,
    LINK_TASK_COMPONENT_ID, LinkConfig, LinkEvent, LinkHandle, QueueError, STREAM_REQUEST_INTERVAL,
    spawn_link,
};
pub use manager::{
    DiscoveryInput, LinkManager, ManagerConfig, MissionTransaction, SIGNING_OBSERVATIONS_EVERY,
    VehicleLink, VehicleLinks,
};
pub use mission_tx::{MISSION_RETRIES, MISSION_RETRY, MISSION_TIMEOUT};
pub use params::PARAM_TIMEOUT;
pub use saved::{LinkStore, MIGRATIONS, SavedLink, SavedLinkId};
pub use signing::{
    KEY_IN_USE, LOAD_MARGIN, MemorySigningTimestamps, RETIRED_KEY_TTL, SIGNING_PENDING,
    SIGNING_SAVE_EVERY, SharedSigning, SigningPhase, SigningTrouble,
};
/// What [`LinkManager::upload_rally`] and [`LinkManager::download_rally`] carry.
pub use simi_mavlink::RallyItem;
pub use stream::{StreamGroup, StreamRate, StreamRates};
pub use timesync::{MAX_TIMESYNC_RTT, TIMESYNC_EVERY_BEATS};
pub use transport::{
    Connect, Destination, EndpointConnector, EndpointTransport, Inbound, SerialPortInfo, Transport,
    serial_ports,
};
