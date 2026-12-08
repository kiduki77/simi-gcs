//! Spec A-15: one sysid answered by two different devices. A command to that sysid could fly
//! either aircraft, so the manager sends nothing to it until the conflict clears.
//!
//! The evidence is the flight controller's board id in AUTOPILOT_VERSION. The same board heard on
//! two links is failover, not a conflict. Source addresses are not evidence: a router may forward
//! one vehicle from several ports. The record is forgotten when the vehicle goes silent on every
//! link, so a sysid handed to a new aircraft does not stay in conflict forever.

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

#[derive(Debug)]
struct Observed {
    /// Links each board was heard on. One board means no conflict.
    boards: Vec<(Board, BTreeSet<LinkId>)>,
}

#[derive(Debug, Default)]
pub(crate) struct Identities {
    vehicles: BTreeMap<Sysid, Observed>,
}

impl Identities {
    /// Records a board id heard for `sysid` on `link`. True when this makes the sysid conflict.
    pub fn observe(&mut self, sysid: Sysid, link: LinkId, board: Board) -> bool {
        let observed = self
            .vehicles
            .entry(sysid)
            .or_insert_with(|| Observed { boards: Vec::new() });
        let was_conflict = observed.boards.len() > 1;
        match observed.boards.iter_mut().find(|(seen, _)| *seen == board) {
            Some((_, links)) => {
                links.insert(link);
            }
            None => observed.boards.push((board, BTreeSet::from([link]))),
        }
        !was_conflict && observed.boards.len() > 1
    }

    /// Forgets the vehicle once it is silent on every link. True when it was in conflict.
    pub fn forget(&mut self, sysid: Sysid) -> bool {
        self.vehicles
            .remove(&sysid)
            .is_some_and(|observed| observed.boards.len() > 1)
    }

    pub fn state(&self, sysid: Sysid) -> IdentityState {
        match self.vehicles.get(&sysid) {
            Some(observed) if observed.boards.len() > 1 => IdentityState::Conflict {
                links: observed
                    .boards
                    .iter()
                    .flat_map(|(_, links)| links.iter().copied())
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
            .is_some_and(|observed| observed.boards.len() > 1)
    }

    pub fn conflicted(&self) -> BTreeSet<Sysid> {
        self.vehicles
            .iter()
            .filter(|(_, observed)| observed.boards.len() > 1)
            .map(|(sysid, _)| *sysid)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_board_on_two_links_is_failover_two_boards_conflict() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let mut identities = Identities::default();
        assert!(!identities.observe(sysid, a, Board::Uid(1)));
        assert!(!identities.observe(sysid, b, Board::Uid(1)));
        assert_eq!(identities.state(sysid), IdentityState::Ok);
        assert!(identities.observe(sysid, a, Board::Uid(2)));
        assert!(
            !identities.observe(sysid, a, Board::Uid(2)),
            "declared once"
        );
        assert_eq!(
            identities.state(sysid),
            IdentityState::Conflict { links: vec![a, b] }
        );
        assert!(identities.forget(sysid));
        assert_eq!(identities.state(sysid), IdentityState::Ok);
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
