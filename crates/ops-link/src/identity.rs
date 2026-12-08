//! Spec A-15: one sysid answered by two different devices. A command to that sysid could fly
//! either aircraft, so the manager sends nothing to it until the conflict clears.
//!
//! The evidence is the flight controller's board id in AUTOPILOT_VERSION, taken only from a link
//! that is a route candidate for the sysid (it heard the sysid's autopilot HEARTBEAT). The same
//! board heard on two links is failover, not a conflict. Source addresses are not evidence: a
//! router may forward one vehicle from several ports. Once the vehicle has a signed route, only
//! signed evidence counts, so an unsigned link cannot block a vehicle that proves its key.
//!
//! A conflict ends in one of two ways. A board is forgotten once every link it was heard on has
//! stopped hearing the sysid (its route there expired after `HEARTBEAT_TIMEOUT` of silence); with
//! one board left there is no conflict. And the whole record is forgotten when the sysid is
//! silent on every link, so a sysid handed to a new aircraft does not stay in conflict forever.
//! Two boards heard on the same link cannot be told apart by link, so such a conflict lasts until
//! the sysid is silent everywhere.

use std::collections::{BTreeMap, BTreeSet};

use ops_api::{IdentityState, LinkId, Sysid};
use simi_mavlink::mavlink::dialects::ardupilotmega::AUTOPILOT_VERSION_DATA;

/// A flight controller's hardware id. ArduPilot often leaves `uid` zero and fills `uid2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Board {
    Uid(u64),
    Uid2([u8; 18]),
}

impl Board {
    pub fn of(version: &AUTOPILOT_VERSION_DATA) -> Option<Self> {
        if version.uid != 0 {
            return Some(Self::Uid(version.uid));
        }
        version
            .uid2
            .iter()
            .any(|byte| *byte != 0)
            .then_some(Self::Uid2(version.uid2))
    }
}

/// One AUTOPILOT_VERSION report as the manager received it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Evidence {
    pub link: LinkId,
    pub board: Board,
    /// The frame passed the link's signature check.
    pub signed: bool,
}

#[derive(Debug)]
struct Seen {
    board: Board,
    signed: bool,
    /// Links the board was heard on that still hear the sysid.
    links: BTreeSet<LinkId>,
}

/// Two boards are a conflict; a third adds nothing.
const MAX_BOARDS: usize = 2;

#[derive(Debug, Default)]
pub(crate) struct Identities {
    vehicles: BTreeMap<Sysid, Vec<Seen>>,
}

impl Identities {
    /// Records a board id heard for `sysid`. The caller passes only evidence from a route
    /// candidate. `signed_route` says the sysid has a signed candidate, which makes unsigned
    /// evidence worthless. True when this makes the sysid conflict.
    pub fn observe(&mut self, sysid: Sysid, evidence: Evidence, signed_route: bool) -> bool {
        if signed_route && !evidence.signed {
            return false;
        }
        let was_conflict = self.in_conflict(sysid);
        let boards = self.vehicles.entry(sysid).or_default();
        if signed_route {
            boards.retain(|seen| seen.signed);
        }
        let room = boards.len() < MAX_BOARDS;
        match boards.iter_mut().find(|seen| seen.board == evidence.board) {
            Some(seen) => {
                seen.links.insert(evidence.link);
                seen.signed |= evidence.signed;
            }
            None if room => boards.push(Seen {
                board: evidence.board,
                signed: evidence.signed,
                links: BTreeSet::from([evidence.link]),
            }),
            None => {}
        }
        !was_conflict && self.in_conflict(sysid)
    }

    /// The sysid gained a signed route: unsigned evidence no longer counts.
    pub fn signed_route(&mut self, sysid: Sysid) {
        if let Some(boards) = self.vehicles.get_mut(&sysid) {
            boards.retain(|seen| seen.signed);
        }
    }

    /// `link` stopped hearing the sysid. A board heard on no remaining link is forgotten.
    pub fn link_lost(&mut self, sysid: Sysid, link: LinkId) {
        if let Some(boards) = self.vehicles.get_mut(&sysid) {
            for seen in boards.iter_mut() {
                seen.links.remove(&link);
            }
            boards.retain(|seen| !seen.links.is_empty());
        }
    }

    /// Keeps only the sysids `heard` says some link still hears.
    pub fn retain(&mut self, heard: impl Fn(Sysid) -> bool) {
        self.vehicles
            .retain(|sysid, boards| !boards.is_empty() && heard(*sysid));
    }

    pub fn state(&self, sysid: Sysid) -> IdentityState {
        match self.vehicles.get(&sysid) {
            Some(boards) if boards.len() > 1 => IdentityState::Conflict {
                links: boards
                    .iter()
                    .flat_map(|seen| seen.links.iter().copied())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            },
            _ => IdentityState::Ok,
        }
    }

    pub fn in_conflict(&self, sysid: Sysid) -> bool {
        self.vehicles
            .get(&sysid)
            .is_some_and(|boards| boards.len() > 1)
    }

    pub fn conflicted(&self) -> BTreeSet<Sysid> {
        self.vehicles
            .iter()
            .filter(|(_, boards)| boards.len() > 1)
            .map(|(sysid, _)| *sysid)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(link: LinkId, uid: u64, signed: bool) -> Evidence {
        Evidence {
            link,
            board: Board::Uid(uid),
            signed,
        }
    }

    #[test]
    fn same_board_on_two_links_is_failover_two_boards_conflict() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let mut identities = Identities::default();
        assert!(!identities.observe(sysid, seen(a, 1, false), false));
        assert!(!identities.observe(sysid, seen(b, 1, false), false));
        assert_eq!(identities.state(sysid), IdentityState::Ok);
        assert!(identities.observe(sysid, seen(a, 2, false), false));
        assert!(
            !identities.observe(sysid, seen(a, 2, false), false),
            "declared once"
        );
        assert_eq!(
            identities.state(sysid),
            IdentityState::Conflict { links: vec![a, b] }
        );
        identities.retain(|_| false);
        assert_eq!(identities.state(sysid), IdentityState::Ok);
    }

    #[test]
    fn conflict_ends_when_every_link_of_one_board_stops_hearing_the_sysid() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b, c) = (LinkId::new(1), LinkId::new(2), LinkId::new(3));
        let mut identities = Identities::default();
        identities.observe(sysid, seen(a, 1, false), false);
        identities.observe(sysid, seen(b, 2, false), false);
        identities.observe(sysid, seen(c, 3, false), false);
        assert_eq!(
            identities.state(sysid),
            IdentityState::Conflict { links: vec![a, b] },
            "a third board is not recorded"
        );
        identities.link_lost(sysid, a);
        assert_eq!(identities.state(sysid), IdentityState::Ok);
    }

    #[test]
    fn unsigned_evidence_never_conflicts_a_signed_vehicle() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let mut identities = Identities::default();
        assert!(!identities.observe(sysid, seen(a, 1, true), true));
        assert!(!identities.observe(sysid, seen(b, 2, false), true));
        assert_eq!(identities.state(sysid), IdentityState::Ok);

        identities.retain(|_| false);
        identities.observe(sysid, seen(b, 2, false), false);
        identities.observe(sysid, seen(b, 3, false), false);
        assert!(identities.in_conflict(sysid));
        identities.signed_route(sysid);
        assert!(
            !identities.in_conflict(sysid),
            "a signed route discards unsigned evidence"
        );
    }

    #[test]
    fn board_falls_back_to_uid2_and_ignores_blank_ids() {
        let mut version = AUTOPILOT_VERSION_DATA::DEFAULT;
        assert_eq!(Board::of(&version), None);
        version.uid2[3] = 9;
        assert!(matches!(Board::of(&version), Some(Board::Uid2(_))));
        version.uid = 42;
        assert_eq!(Board::of(&version), Some(Board::Uid(42)));
    }
}
