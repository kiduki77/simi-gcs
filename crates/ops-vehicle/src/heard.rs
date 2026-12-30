//! Each link's own autopilot HEARTBEATs, kept apart from the merged snapshot so telemetry can
//! confirm a command per link (issues #119, #130, spec A-15, A-19). The router records every
//! listed vehicle's HEARTBEAT, counted by the identity rule or not, and sets the identity and the
//! sole boards in the same value, so a reader never judges a HEARTBEAT by an older identity.

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_api::{Armed, BoardId, IdentityState, LinkId, MavlinkFrame, Stamp, Sysid};
use simi_mavlink::Mode;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMessage;

use crate::decode::{DecodedTelemetry, decode};
use crate::fleet::LinkView;

/// One autopilot HEARTBEAT as one link carried it, decoded with that frame's own profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Beat {
    pub mode: Mode,
    pub armed: Armed,
    pub at: Stamp,
}

impl Beat {
    /// `None` for anything but an autopilot HEARTBEAT.
    pub(crate) fn of(frame: &MavlinkFrame) -> Option<Self> {
        if !matches!(frame.message, MavMessage::HEARTBEAT(_)) {
            return None;
        }
        let tagged = decode(frame)?;
        let (mut mode, mut armed) = (None, None);
        for telemetry in tagged.telemetry {
            match telemetry {
                DecodedTelemetry::Mode(shown) => mode = Some(shown),
                DecodedTelemetry::Armed(shown) => armed = Some(shown),
                _ => {}
            }
        }
        Some(Self {
            mode: mode?,
            armed: armed?,
            at: tagged.at,
        })
    }
}

/// The latest two beats one link carried for one vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinkBeats {
    pub latest: Beat,
    pub previous: Option<Beat>,
}

impl LinkBeats {
    /// A beat the link received before its latest one arrived late and never replaces it.
    fn heard(&mut self, beat: Beat) {
        if beat.at.mono >= self.latest.at.mono {
            self.previous = Some(self.latest);
            self.latest = beat;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeardVehicle {
    pub links: BTreeMap<LinkId, LinkBeats>,
    pub sole_boards: BTreeMap<LinkId, BoardId>,
    /// The identity the router judged these beats by, set in the same refresh as `sole_boards`.
    pub identity: IdentityState,
}

impl HeardVehicle {
    /// A vehicle the link manager lists as `view`, no HEARTBEAT recorded yet.
    pub(crate) fn listed(view: &LinkView) -> Self {
        Self {
            links: BTreeMap::new(),
            sole_boards: view.sole_boards.clone(),
            identity: view.identity.clone(),
        }
    }

    pub(crate) fn heard(&mut self, link: LinkId, beat: Beat) {
        self.links
            .entry(link)
            .and_modify(|beats| beats.heard(beat))
            .or_insert(LinkBeats {
                latest: beat,
                previous: None,
            });
    }
}

pub(crate) type Heard = Arc<BTreeMap<Sysid, Arc<HeardVehicle>>>;
