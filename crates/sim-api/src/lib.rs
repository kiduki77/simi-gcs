//! The operations a paired Simi Studio calls on a GCS to attach simulated vehicles, under
//! [`SIM_API`] on the GCS studio-link listener, and the port Studio programs against.
//!
//! A slot n of a sim PC is reached on three ports: the GCS listens for the vehicle's MAVLink on
//! its own UDP 47100+4n, dials the sim companion on the sim PC at 47101+4n, and pulls its video
//! from RTSP 47102+4n.
//!
//! Studio calls a GCS through [`client::SimClient`] (feature `client`), which implements
//! [`SimHostPort`] over a transport Studio supplies (pinned TLS, retries).

#[cfg(feature = "client")]
pub mod client;
pub mod rehearsal;

use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;

use design_api::VehicleDesignRef;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Where the GCS nests these operations on its studio-link listener.
pub const SIM_API: &str = "/api/sim/v1";
/// Slots 0 to 15.
pub const SLOTS: u8 = 16;
const FIRST_PORT: u16 = 47100;
/// The code the GCS answers a `GET` of an unknown attachment with.
pub const ATTACHMENT_NOT_FOUND: &str = "attachment_not_found";

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The three ports of one slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SlotPorts {
    /// UDP on the GCS. The sim vehicle's MAVLink arrives here.
    pub mavlink: u16,
    /// TCP on the sim PC. The sim companion's agent listens here.
    pub companion: u16,
    /// RTSP on the sim PC.
    pub video: u16,
}

impl SlotPorts {
    /// `None` past the 16 slots.
    pub fn of(slot: u8) -> Option<SlotPorts> {
        (slot < SLOTS).then(|| {
            let base = FIRST_PORT + 4 * u16::from(slot);
            SlotPorts {
                mavlink: base,
                companion: base + 1,
                video: base + 2,
            }
        })
    }
}

/// `POST /attachments`. Attaching is idempotent by `studio_instance_id`, `run_id` and `slot`:
/// the same request again answers the attachment it made.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachRequest {
    /// The Studio installation. 1 to 64 of `A-Z a-z 0-9 . _ -`.
    pub studio_instance_id: String,
    /// The simulation run. Same characters as `studio_instance_id`.
    pub run_id: String,
    /// 0 to 15. Slot n uses UDP 47100+4n on the GCS and 47101+4n, 47102+4n on the sim PC.
    pub slot: u8,
    /// What operators see. Registered like a real vehicle's name.
    pub vehicle_name: String,
    #[schema(value_type = String)]
    pub sim_pc_addr: IpAddr,
    pub design_ref: VehicleDesignRef,
    pub companion: SimCompanion,
}

impl fmt::Debug for AttachRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachRequest")
            .field("studio_instance_id", &self.studio_instance_id)
            .field("run_id", &self.run_id)
            .field("slot", &self.slot)
            .field("vehicle_name", &self.vehicle_name)
            .field("sim_pc_addr", &self.sim_pc_addr)
            .field("design_ref", &self.design_ref)
            .field("companion", &self.companion)
            .finish()
    }
}

/// The sim companion's agent, paired the way a real drone's is. Studio runs `dxsky pair` in it
/// and passes the code it shows.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SimCompanion {
    pub device_id: String,
    pub pairing_code: String,
}

impl fmt::Debug for SimCompanion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimCompanion")
            .field("device_id", &self.device_id)
            .field("pairing_code", &"..")
            .finish()
    }
}

/// Valid while the GCS runs. A GCS that restarts forgets every attachment, and Studio attaches
/// again.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema)]
#[serde(transparent)]
pub struct AttachmentId(String);

impl AttachmentId {
    pub fn new(id: String) -> AttachmentId {
        AttachmentId(id)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AttachmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A sim vehicle the GCS flies like a real one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Attachment {
    pub id: AttachmentId,
    /// The Studio's name, as its service token is named. Operators see it next to the vehicle.
    pub studio: String,
    pub studio_instance_id: String,
    pub run_id: String,
    pub slot: u8,
    pub ports: SlotPorts,
    /// The sysid the GCS gave the vehicle. The sim autopilot must fly as it; the GCS hears no
    /// other sysid on this slot.
    pub sysid: u8,
    pub vehicle_name: String,
    #[schema(value_type = String)]
    pub sim_pc_addr: IpAddr,
    pub device_id: String,
    pub design_ref: VehicleDesignRef,
    /// False when the GCS has not imported the design, so the vehicle shows without it.
    pub design_linked: bool,
    /// Unix milliseconds.
    pub attached_at: i64,
    pub state: AttachmentState,
}

/// Whether the sim vehicle still flies on this GCS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentState {
    Attached,
    /// Another link heard the sysid, so a real vehicle flies as it. The GCS undid every sim
    /// step and left the real vehicle alone. Detach, then attach again for a new sysid.
    Displaced,
}

/// The attach steps, in the order the GCS takes them. A failed step undoes every step before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttachStep {
    /// A sysid no live link, registered vehicle, or paired device has.
    AssignSysid,
    /// The MAVLink link on UDP 47100+4n, admitting only the assigned sysid.
    OpenLink,
    /// Enrolls the sim companion at 47101+4n as the assigned sysid.
    PairCompanion,
    RegisterCamera,
    StartVideo,
    RegisterRelayPath,
    /// Shows the vehicle as a sim vehicle, with its design.
    MarkOrigin,
}

impl AttachStep {
    pub const ALL: [AttachStep; 7] = [
        AttachStep::AssignSysid,
        AttachStep::OpenLink,
        AttachStep::PairCompanion,
        AttachStep::RegisterCamera,
        AttachStep::StartVideo,
        AttachStep::RegisterRelayPath,
        AttachStep::MarkOrigin,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AttachStep::AssignSysid => "assign_sysid",
            AttachStep::OpenLink => "open_link",
            AttachStep::PairCompanion => "pair_companion",
            AttachStep::RegisterCamera => "register_camera",
            AttachStep::StartVideo => "start_video",
            AttachStep::RegisterRelayPath => "register_relay_path",
            AttachStep::MarkOrigin => "mark_origin",
        }
    }
}

/// An error answer of the GCS: its envelope, with the failed step lifted out of `params`.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub code: String,
    /// The attach step that failed. Every step before it was undone.
    pub step: Option<AttachStep>,
    pub params: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SimHostError {
    Refused(Refusal),
    /// The transport could not get an answer.
    Unreachable(String),
    /// The answer was not what the operation returns.
    BadResponse(String),
}

impl fmt::Display for SimHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SimHostError::Refused(refusal) => match refusal.step {
                Some(step) => write!(f, "{} at {}", refusal.code, step.as_str()),
                None => f.write_str(&refusal.code),
            },
            SimHostError::Unreachable(reason) => write!(f, "GCS unreachable: {reason}"),
            SimHostError::BadResponse(reason) => write!(f, "unexpected GCS answer: {reason}"),
        }
    }
}

impl std::error::Error for SimHostError {}

/// The GCS as Studio attaches through it.
pub trait SimHostPort: Send + Sync {
    fn attach(&self, request: AttachRequest) -> BoxFuture<'_, Result<Attachment, SimHostError>>;

    /// Undoes every attach step. Detaching what is not attached succeeds.
    fn detach<'a>(&'a self, id: &'a AttachmentId) -> BoxFuture<'a, Result<(), SimHostError>>;

    fn attachment<'a>(
        &'a self,
        id: &'a AttachmentId,
    ) -> BoxFuture<'a, Result<Option<Attachment>, SimHostError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_ports_follow_47100_plus_4n() {
        assert_eq!(
            SlotPorts::of(0),
            Some(SlotPorts {
                mavlink: 47100,
                companion: 47101,
                video: 47102,
            })
        );
        assert_eq!(SlotPorts::of(15).map(|p| p.video), Some(47162));
        assert_eq!(SlotPorts::of(16), None);
    }

    #[test]
    fn a_pairing_code_never_prints() {
        let companion = SimCompanion {
            device_id: "dx-1".to_owned(),
            pairing_code: "ABCDE-FGHJK".to_owned(),
        };
        assert!(!format!("{companion:?}").contains("ABCDE"));
    }
}
