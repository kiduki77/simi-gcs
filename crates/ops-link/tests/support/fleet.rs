//! A link manager on fake links, and the vehicle-side frames tests feed it.

use std::collections::HashMap;
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};

use ops_api::{
    Host, IdentityState, LinkEndpoint, LinkId, LinkOrigin, LinkRole, LinkSpec, LinkState,
    SigningKey, SigningObservation, SigningTable, Sysid, VehicleKeys, VehicleSigning, VersionedKey,
};
use ops_link::{DiscoveryInput, LinkManager, ManagerConfig, MemorySigningTimestamps, VehicleLink};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    AUTOPILOT_VERSION_DATA, COMMAND_ACK_DATA, MavCmd, MavMessage, MavParamType, MavResult,
    PARAM_VALUE_DATA,
};
use simi_mavlink::mavlink::{MAVLinkV2MessageRaw, MavHeader};

use super::{FakeLink, settle};

/// Fake links by endpoint. A link the manager opens to an endpoint talks to the same fake the
/// test holds for it.
#[derive(Clone, Default)]
pub struct FakeNet {
    links: Arc<Mutex<HashMap<LinkEndpoint, FakeLink>>>,
    /// The signing timestamp store every manager on this net shares, as one database would.
    pub timestamps: Arc<MemorySigningTimestamps>,
}

impl FakeNet {
    pub fn link(&self, endpoint: &LinkEndpoint) -> FakeLink {
        let mut links = self.links.lock().unwrap();
        links.entry(endpoint.clone()).or_default().clone()
    }

    pub fn manager(&self) -> LinkManager {
        self.manager_with(None)
    }

    pub fn manager_with(&self, discovery: Option<DiscoveryInput>) -> LinkManager {
        self.manager_signed(discovery, SigningTable::new())
    }

    /// A manager whose links start with `signing`, as the app starts it.
    pub fn manager_signed(
        &self,
        discovery: Option<DiscoveryInput>,
        signing: SigningTable,
    ) -> LinkManager {
        let net = self.clone();
        let config = ManagerConfig {
            stream_rates: ops_link::StreamRates::DEFAULT,
            discovery,
            signing,
            signing_floors: self.timestamps.floors(),
            signing_timestamps: self.timestamps.clone(),
        };
        LinkManager::spawn_with(config, move |endpoint: &LinkEndpoint| net.link(endpoint))
    }
}

pub fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

pub fn port(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value).unwrap()
}

pub fn endpoint(host: &str, port_number: u16) -> LinkEndpoint {
    LinkEndpoint::UdpClient {
        host: Host::new(host).unwrap(),
        port: port(port_number),
    }
}

pub fn spec(endpoint: LinkEndpoint, role: LinkRole) -> LinkSpec {
    LinkSpec {
        endpoint,
        role,
        origin: LinkOrigin::Manual,
    }
}

pub fn versioned(key: [u8; 32], version: u32) -> VersionedKey {
    VersionedKey {
        key: SigningKey(key),
        version,
    }
}

/// One vehicle's signing keys: `current` is version 1, `pending` version 2.
pub fn vehicle_keys(
    current: [u8; 32],
    pending: Option<[u8; 32]>,
    enforce_inbound: bool,
) -> VehicleSigning {
    VehicleSigning::Keys(VehicleKeys {
        current: versioned(current, 1),
        pending: pending.map(|key| versioned(key, 2)),
        enforce_inbound,
        require_signed_beacon: false,
    })
}

pub fn signing_table(vehicles: &[(u8, VehicleSigning)]) -> SigningTable {
    vehicles
        .iter()
        .map(|(vehicle, keys)| (sysid(*vehicle), keys.clone()))
        .collect()
}

/// Makes `vehicles` the signed vehicles of every link.
pub async fn sign_vehicles(manager: &LinkManager, vehicles: &[(u8, VehicleSigning)]) {
    manager.set_signing(signing_table(vehicles)).await.unwrap();
    settle_all().await;
}

/// What the links saw of a signed vehicle's frames, as last published.
pub fn observed(manager: &LinkManager, vehicle: u8) -> SigningObservation {
    let seen = manager.signing_observations();
    let seen = seen.borrow();
    seen.get(&sysid(vehicle)).copied().unwrap_or_default()
}

/// Lets the manager and its link tasks handle everything already delivered.
pub async fn settle_all() {
    for _ in 0..8 {
        settle().await;
    }
}

/// Lets the store task finish what the managers asked of it. The paused clock does not move
/// while a blocking store call runs.
pub async fn store_settled() {
    settle_all().await;
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    settle_all().await;
}

pub fn vehicle(manager: &LinkManager, sysid: Sysid) -> Option<VehicleLink> {
    manager.vehicle_links().borrow().get(&sysid).cloned()
}

/// The link the vehicle is routed through, if it is reachable.
pub fn route_link(manager: &LinkManager, sysid: Sysid) -> Option<LinkId> {
    match vehicle(manager, sysid)?.link {
        LinkState::Alive { route, .. } => Some(route.link),
        LinkState::NeverSeen | LinkState::Lost { .. } => None,
    }
}

pub fn identity(manager: &LinkManager, sysid: Sysid) -> Option<IdentityState> {
    vehicle(manager, sysid).map(|vehicle| vehicle.identity)
}

pub fn from(sysid: u8, component: u8, message: &MavMessage) -> Vec<u8> {
    super::frame(sysid, component, message)
}

/// A COMMAND_ACK from `component`, naming `requester` as (system, component).
pub fn command_ack(
    sysid: u8,
    component: u8,
    command: MavCmd,
    result: MavResult,
    requester: (u8, u8),
) -> Vec<u8> {
    let ack = COMMAND_ACK_DATA {
        command,
        result,
        target_system: requester.0,
        target_component: requester.1,
        ..COMMAND_ACK_DATA::DEFAULT
    };
    from(sysid, component, &MavMessage::COMMAND_ACK(ack))
}

pub fn autopilot_version(sysid: u8, uid: u64) -> Vec<u8> {
    let version = AUTOPILOT_VERSION_DATA {
        uid,
        ..AUTOPILOT_VERSION_DATA::DEFAULT
    };
    from(sysid, 1, &MavMessage::AUTOPILOT_VERSION(version))
}

pub fn param_value(sysid: u8, name: &str, value: f32, index: u16, count: u16) -> Vec<u8> {
    let value = PARAM_VALUE_DATA {
        param_value: value,
        param_count: count,
        param_index: index,
        param_id: name.into(),
        param_type: MavParamType::MAV_PARAM_TYPE_REAL32,
    };
    from(sysid, 1, &MavMessage::PARAM_VALUE(value))
}

/// A frame from the vehicle signed with `key` at `timestamp`.
/// The signing time when the test process started. Test timestamps count from here, so they are
/// fresh against the GCS signing clock.
pub fn signing_base() -> u64 {
    static BASE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BASE.get_or_init(|| simi_mavlink::keyring::timestamp_at(std::time::SystemTime::now()))
}

/// A frame signed `timestamp` units after [`signing_base`].
pub fn signed(
    sysid: u8,
    component: u8,
    message: &MavMessage,
    key: [u8; 32],
    timestamp: u64,
) -> Vec<u8> {
    signed_on(0, sysid, component, message, key, timestamp)
}

/// Like [`signed`], on signing link id `link_id`: another stream of the same sender.
pub fn signed_on(
    link_id: u8,
    sysid: u8,
    component: u8,
    message: &MavMessage,
    key: [u8; 32],
    timestamp: u64,
) -> Vec<u8> {
    let timestamp = signing_base() + timestamp;
    let header = MavHeader {
        system_id: u32::from(sysid),
        component_id: component,
        sequence: 0,
    };
    let mut raw = MAVLinkV2MessageRaw::new();
    raw.serialize_message_for_signing(header, message);
    raw.signature_timestamp_bytes_mut()
        .copy_from_slice(&timestamp.to_le_bytes()[..6]);
    *raw.signature_link_id_mut() = link_id;
    let mut signature = [0u8; 6];
    raw.calculate_signature(&key, &mut signature);
    raw.signature_value_mut().copy_from_slice(&signature);
    raw.raw_bytes().to_vec()
}

/// Whether a frame the GCS sent carries a valid signature under `key`.
pub fn signed_with(bytes: &[u8], key: [u8; 32]) -> bool {
    let mut buffer = [0u8; 283];
    if bytes.len() > buffer.len() || bytes.first() != Some(&0xFD) || bytes[2] & 1 == 0 {
        return false;
    }
    buffer[..bytes.len()].copy_from_slice(bytes);
    let raw = MAVLinkV2MessageRaw::from_bytes_unparsed(buffer);
    let mut expected = [0u8; 6];
    raw.calculate_signature(&key, &mut expected);
    expected == raw.signature_value()
}
