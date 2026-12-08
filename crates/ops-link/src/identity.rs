//! Spec A-15: one sysid answered by two different devices. A command to that sysid could fly
//! either aircraft, so the manager sends it nothing but the A-26 emergency commands, which go to
//! every link that hears it, until the conflict clears.
//!
//! The evidence is the flight controller's board id in AUTOPILOT_VERSION, taken only from a
//! configured link that is a route candidate for the sysid (it heard the sysid's autopilot
//! HEARTBEAT). The same board heard on two links is failover, not a conflict. Source addresses are
//! not evidence: a router may forward one vehicle from several ports. Once the vehicle has a
//! signed route, only signed evidence counts, so an unsigned link cannot block a vehicle that
//! proves its key.
//!
//! A conflict ends in one of four ways. While it lasts the manager asks for AUTOPILOT_VERSION
//! every [`PROBE_EVERY`], and a board that has not answered for [`ANSWER_WINDOW`] while another
//! did is forgotten. The window counts from the later of its last answer and the start of the
//! conflict, so each board gets a full window to answer the probes. A board is forgotten once
//! every link it was heard on has stopped hearing the sysid (its route there expired after
//! `HEARTBEAT_TIMEOUT` of silence). An administrator may trust one board, and evidence from any
//! other is ignored from then on. And the whole record is forgotten when the sysid is silent on
//! every link, so a sysid handed to a new aircraft does not stay in conflict forever.
//!
//! A board dropped while another is kept may still be on the air. Every link where only the
//! dropped board was heard is excluded from route choice, until that link reports the kept board
//! or stops hearing the sysid.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use ops_api::{BoardId, IdentityState, LinkId, Sysid};
use simi_mavlink::mavlink::dialects::ardupilotmega::AUTOPILOT_VERSION_DATA;

/// How often a sysid in conflict is asked for AUTOPILOT_VERSION.
pub const PROBE_EVERY: Duration = Duration::from_secs(10);
/// A board that has not answered this long, while another board did, no longer counts.
pub const ANSWER_WINDOW: Duration = Duration::from_secs(30);

/// The board id in AUTOPILOT_VERSION. `uid` when set, else `uid2`, else none.
pub(crate) fn board_of(version: &AUTOPILOT_VERSION_DATA) -> Option<BoardId> {
    if version.uid != 0 {
        return Some(BoardId::Uid(version.uid));
    }
    version
        .uid2
        .iter()
        .any(|byte| *byte != 0)
        .then_some(BoardId::Uid2(version.uid2))
}

/// One AUTOPILOT_VERSION report as the manager received it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Evidence {
    pub link: LinkId,
    pub board: BoardId,
    /// The frame passed the link's signature check.
    pub signed: bool,
    pub at: Instant,
}

#[derive(Debug)]
struct Seen {
    board: BoardId,
    signed: bool,
    /// Links the board was heard on that still hear the sysid.
    links: BTreeSet<LinkId>,
    last_answer: Instant,
}

#[derive(Debug, Default)]
struct Record {
    boards: Vec<Seen>,
    /// The board an administrator trusts. Evidence from any other board is ignored.
    trusted: Option<BoardId>,
    /// The board kept when the last other board was dropped.
    kept: Option<BoardId>,
    /// Links where a dropped board was heard and the kept board was not. No route uses them.
    excluded: BTreeSet<LinkId>,
    /// When the current conflict started.
    conflict_since: Option<Instant>,
}

impl Record {
    /// Drops the boards `keep` refuses. When one board is left, it is the kept board and every
    /// link only the dropped boards were heard on is excluded.
    fn drop_boards(&mut self, keep: impl Fn(&Seen) -> bool) {
        let (kept, dropped): (Vec<Seen>, Vec<Seen>) = self.boards.drain(..).partition(keep);
        self.boards = kept;
        let [survivor] = self.boards.as_slice() else {
            return;
        };
        if dropped.is_empty() {
            return;
        }
        self.kept = Some(survivor.board);
        self.excluded.retain(|link| !survivor.links.contains(link));
        self.excluded.extend(
            dropped
                .iter()
                .flat_map(|seen| seen.links.iter())
                .filter(|link| !survivor.links.contains(link)),
        );
    }

    /// Notes which board `link` reports: the kept board lifts its exclusion, another board on a
    /// link the kept board was not heard on excludes it.
    fn reported(&mut self, link: LinkId, board: BoardId) {
        let Some(kept) = self.kept else {
            return;
        };
        if board == kept {
            self.excluded.remove(&link);
            return;
        }
        let kept_there = self
            .boards
            .iter()
            .any(|seen| seen.board == kept && seen.links.contains(&link));
        if !kept_there {
            self.excluded.insert(link);
        }
    }
}

/// Two boards are a conflict; a third adds nothing.
const MAX_BOARDS: usize = 2;

#[derive(Debug, Default)]
pub(crate) struct Identities {
    vehicles: BTreeMap<Sysid, Record>,
    next_probe: Option<Instant>,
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
        let record = self.vehicles.entry(sysid).or_default();
        record.reported(evidence.link, evidence.board);
        if record
            .trusted
            .is_some_and(|trusted| trusted != evidence.board)
        {
            return false;
        }
        if signed_route {
            record.drop_boards(|seen| seen.signed);
        }
        let boards = &mut record.boards;
        let room = boards.len() < MAX_BOARDS;
        match boards.iter_mut().find(|seen| seen.board == evidence.board) {
            Some(seen) => {
                seen.links.insert(evidence.link);
                seen.signed |= evidence.signed;
                seen.last_answer = evidence.at;
            }
            None if room => boards.push(Seen {
                board: evidence.board,
                signed: evidence.signed,
                links: BTreeSet::from([evidence.link]),
                last_answer: evidence.at,
            }),
            None => {}
        }
        let started = !was_conflict && record.boards.len() > 1;
        if started {
            record.conflict_since = Some(evidence.at);
            self.next_probe = Some(evidence.at);
        }
        started
    }

    /// The sysid gained a signed route: unsigned evidence no longer counts.
    pub fn signed_route(&mut self, sysid: Sysid) {
        if let Some(record) = self.vehicles.get_mut(&sysid) {
            record.drop_boards(|seen| seen.signed);
        }
    }

    /// `link` stopped hearing the sysid. A board heard on no remaining link is forgotten.
    pub fn link_lost(&mut self, sysid: Sysid, link: LinkId) {
        if let Some(record) = self.vehicles.get_mut(&sysid) {
            record.excluded.remove(&link);
            for seen in &mut record.boards {
                seen.links.remove(&link);
            }
            record.boards.retain(|seen| !seen.links.is_empty());
        }
    }

    /// Keeps only the sysids `heard` says some link still hears. A record that still trusts or
    /// excludes something stays while the sysid is heard, even with no board left.
    pub fn retain(&mut self, heard: impl Fn(Sysid) -> bool) {
        self.vehicles.retain(|sysid, record| {
            let holds = !record.boards.is_empty()
                || record.trusted.is_some()
                || !record.excluded.is_empty();
            holds && heard(*sysid)
        });
    }

    /// Trusts `board` as `sysid` and forgets every other board. False when the board was not
    /// heard as the sysid.
    pub fn acknowledge(&mut self, sysid: Sysid, board: BoardId) -> bool {
        let Some(record) = self.vehicles.get_mut(&sysid) else {
            return false;
        };
        if !record.boards.iter().any(|seen| seen.board == board) {
            return false;
        }
        record.drop_boards(|seen| seen.board == board);
        record.trusted = Some(board);
        true
    }

    /// When the sysids in conflict are next asked for AUTOPILOT_VERSION.
    pub fn next_probe(&self) -> Option<Instant> {
        self.next_probe
    }

    /// Forgets boards that stopped answering while another answered, and returns the sysids still
    /// in conflict, which the caller asks for AUTOPILOT_VERSION again.
    pub fn probe(&mut self, now: Instant) -> BTreeSet<Sysid> {
        for record in self.vehicles.values_mut() {
            let since = record.conflict_since;
            let answering = |seen: &Seen| {
                let from = since.map_or(seen.last_answer, |since| since.max(seen.last_answer));
                now.saturating_duration_since(from) < ANSWER_WINDOW
            };
            if record.boards.len() > 1 && record.boards.iter().any(answering) {
                record.drop_boards(answering);
            }
        }
        let conflicted = self.conflicted();
        self.next_probe = (!conflicted.is_empty()).then_some(now + PROBE_EVERY);
        conflicted
    }

    pub fn state(&self, sysid: Sysid) -> IdentityState {
        match self.vehicles.get(&sysid) {
            Some(record) if record.boards.len() > 1 => IdentityState::Conflict {
                links: record
                    .boards
                    .iter()
                    .flat_map(|seen| seen.links.iter().copied())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            },
            _ => IdentityState::Ok,
        }
    }

    /// Links no route to `sysid` may use: only a dropped board was heard there.
    pub fn excluded(&self, sysid: Sysid) -> BTreeSet<LinkId> {
        self.vehicles
            .get(&sysid)
            .map(|record| record.excluded.clone())
            .unwrap_or_default()
    }

    /// The boards heard as `sysid`.
    pub fn boards(&self, sysid: Sysid) -> Vec<BoardId> {
        self.vehicles.get(&sysid).map_or_else(Vec::new, |record| {
            record.boards.iter().map(|seen| seen.board).collect()
        })
    }

    pub fn in_conflict(&self, sysid: Sysid) -> bool {
        self.vehicles
            .get(&sysid)
            .is_some_and(|record| record.boards.len() > 1)
    }

    pub fn conflicted(&self) -> BTreeSet<Sysid> {
        self.vehicles
            .iter()
            .filter(|(_, record)| record.boards.len() > 1)
            .map(|(sysid, _)| *sysid)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(link: LinkId, uid: u64, signed: bool) -> Evidence {
        seen_at(link, uid, signed, Instant::now())
    }

    fn seen_at(link: LinkId, uid: u64, signed: bool, at: Instant) -> Evidence {
        Evidence {
            link,
            board: BoardId::Uid(uid),
            signed,
            at,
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
    fn a_board_silent_for_the_answer_window_while_another_answers_is_forgotten() {
        let sysid = Sysid::new(5).unwrap();
        let a = LinkId::new(1);
        let start = Instant::now();
        let mut identities = Identities::default();
        identities.observe(sysid, seen_at(a, 1, false, start), false);
        assert!(identities.observe(sysid, seen_at(a, 2, false, start), false));
        assert_eq!(identities.next_probe(), Some(start), "asked at once");
        let almost = start + ANSWER_WINDOW - Duration::from_millis(1);
        identities.observe(sysid, seen_at(a, 1, false, almost), false);
        assert_eq!(identities.probe(almost), BTreeSet::from([sysid]));
        assert_eq!(identities.next_probe(), Some(almost + PROBE_EVERY));
        let silent = start + ANSWER_WINDOW;
        assert!(identities.probe(silent).is_empty());
        assert_eq!(identities.boards(sysid), vec![BoardId::Uid(1)]);
        assert_eq!(identities.next_probe(), None);

        let mut both_quiet = Identities::default();
        both_quiet.observe(sysid, seen_at(a, 1, false, start), false);
        both_quiet.observe(sysid, seen_at(a, 2, false, start), false);
        assert_eq!(
            both_quiet.probe(silent),
            BTreeSet::from([sysid]),
            "no board answered, so nothing is known"
        );
    }

    #[test]
    fn a_trusted_board_ends_the_conflict_and_mutes_the_other() {
        let sysid = Sysid::new(5).unwrap();
        let a = LinkId::new(1);
        let mut identities = Identities::default();
        identities.observe(sysid, seen(a, 1, false), false);
        identities.observe(sysid, seen(a, 2, false), false);
        assert!(!identities.acknowledge(sysid, BoardId::Uid(3)));
        assert!(identities.in_conflict(sysid));
        assert!(identities.acknowledge(sysid, BoardId::Uid(2)));
        assert!(!identities.in_conflict(sysid));
        assert!(!identities.observe(sysid, seen(a, 1, false), false));
        assert_eq!(identities.boards(sysid), vec![BoardId::Uid(2)]);
    }

    #[test]
    fn links_only_a_dropped_board_was_heard_on_stay_excluded_until_cleared() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b, c) = (LinkId::new(1), LinkId::new(2), LinkId::new(3));
        let mut identities = Identities::default();
        identities.observe(sysid, seen(a, 2, false), false);
        identities.observe(sysid, seen(c, 2, false), false);
        identities.observe(sysid, seen(b, 1, false), false);
        identities.observe(sysid, seen(c, 1, false), false);
        assert!(
            identities.excluded(sysid).is_empty(),
            "nothing is dropped yet"
        );
        assert!(identities.acknowledge(sysid, BoardId::Uid(1)));
        assert_eq!(
            identities.excluded(sysid),
            BTreeSet::from([a]),
            "c also heard the kept board"
        );
        identities.link_lost(sysid, b);
        identities.link_lost(sysid, c);
        identities.retain(|_| true);
        assert_eq!(
            identities.excluded(sysid),
            BTreeSet::from([a]),
            "the exclusion outlives the kept board"
        );
        identities.observe(sysid, seen(c, 2, false), false);
        assert_eq!(identities.excluded(sysid), BTreeSet::from([a, c]));
        identities.observe(sysid, seen(a, 1, false), false);
        assert_eq!(identities.excluded(sysid), BTreeSet::from([c]));
        identities.link_lost(sysid, c);
        assert!(identities.excluded(sysid).is_empty());
        identities.retain(|_| false);
        assert!(identities.excluded(sysid).is_empty());
    }

    #[test]
    fn keeping_the_other_board_later_lifts_its_links() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let start = Instant::now();
        let mut identities = Identities::default();
        identities.observe(sysid, seen_at(a, 1, false, start), false);
        identities.observe(sysid, seen_at(b, 2, false, start), false);
        let first = start + ANSWER_WINDOW;
        identities.observe(sysid, seen_at(b, 2, false, first), false);
        identities.probe(first);
        assert_eq!(identities.excluded(sysid), BTreeSet::from([a]));
        assert!(identities.observe(sysid, seen_at(a, 1, false, first), false));
        let second = first + ANSWER_WINDOW;
        identities.observe(sysid, seen_at(a, 1, false, second), false);
        identities.probe(second);
        assert_eq!(identities.boards(sysid), vec![BoardId::Uid(1)]);
        assert_eq!(
            identities.excluded(sysid),
            BTreeSet::from([b]),
            "board 1 is kept now, so its link carries routes again"
        );
    }

    #[test]
    fn a_late_conflict_counts_the_window_from_its_start() {
        let sysid = Sysid::new(5).unwrap();
        let a = LinkId::new(1);
        let start = Instant::now();
        let late = start + ANSWER_WINDOW + Duration::from_secs(1);
        let mut identities = Identities::default();
        identities.observe(sysid, seen_at(a, 1, false, start), false);
        assert!(identities.observe(sysid, seen_at(a, 2, false, late), false));
        assert_eq!(identities.probe(late), BTreeSet::from([sysid]));
        let nearly = late + ANSWER_WINDOW - Duration::from_millis(1);
        assert_eq!(identities.probe(nearly), BTreeSet::from([sysid]));
        identities.observe(sysid, seen_at(a, 1, false, nearly), false);
        assert!(identities.probe(late + ANSWER_WINDOW).is_empty());
        assert_eq!(identities.boards(sysid), vec![BoardId::Uid(1)]);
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
    fn signed_evidence_drops_unsigned_boards_and_stays_signed() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let mut identities = Identities::default();
        identities.observe(sysid, seen(a, 1, true), false);
        identities.observe(sysid, seen(b, 2, false), false);
        assert!(identities.in_conflict(sysid));
        identities.observe(sysid, seen(a, 1, true), true);
        assert!(
            !identities.in_conflict(sysid),
            "signed evidence on a signed route discards the unsigned board"
        );
        assert_eq!(identities.excluded(sysid), BTreeSet::from([b]));
        identities.observe(sysid, seen(b, 1, false), false);
        identities.signed_route(sysid);
        assert_eq!(
            identities.boards(sysid),
            vec![BoardId::Uid(1)],
            "one unsigned report of a signed board does not unsign it"
        );
    }

    #[test]
    fn board_falls_back_to_uid2_and_ignores_blank_ids() {
        let mut version = AUTOPILOT_VERSION_DATA::DEFAULT;
        assert_eq!(board_of(&version), None);
        version.uid2[3] = 9;
        assert!(matches!(board_of(&version), Some(BoardId::Uid2(_))));
        version.uid = 42;
        assert_eq!(board_of(&version), Some(BoardId::Uid(42)));
    }
}
