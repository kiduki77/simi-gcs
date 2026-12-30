//! Spec A-15: one sysid answered by two different devices. A command to that sysid could fly
//! either aircraft.
//!
//! The evidence is the flight controller's board id in AUTOPILOT_VERSION, taken only from a
//! configured link that is a route candidate for the sysid (it heard the sysid's autopilot
//! HEARTBEAT). The same board heard on two links is failover, not a conflict. Source addresses are
//! not evidence: a router may forward one vehicle from several ports. Once the vehicle has a
//! signed route, only signed evidence moves the state, so an unsigned link cannot block a vehicle
//! that proves its key.
//!
//! Each sysid is in one [`Phase`], and the transitions are these.
//!
//! | Phase             | Event                                             | Next              |
//! |-------------------|---------------------------------------------------|-------------------|
//! | `Open(None)`      | board `a` reported                                | `Open(a)`         |
//! | `Open(a)`         | board `b` reported                                | `Conflict(a, b)`  |
//! | `Open(a)`         | every link that heard `a` stops hearing the sysid | `Open(None)`      |
//! | `Conflict(a, b)`  | `a` answered within [`ANSWER_WINDOW`], `b` did not | `Kept(a, Rule)`   |
//! | `Conflict(a, b)`  | every link that heard `b` stops hearing the sysid | `Kept(a, Rule)`   |
//! | `Conflict(a, b)`  | a signed route appears and only `a` was signed    | `Kept(a, Rule)`   |
//! | `Kept(k, Rule)`   | board `b` reported while `k` is still heard       | `Conflict(k, b)`  |
//! | any               | administrator trusts `b`, heard now               | `Kept(b, Admin)`  |
//! | `Open`, `Conflict`| the sysid is silent on every link                 | forgotten         |
//! | `Kept(k, _)`      | the sysid is silent on every link                 | `Kept(k, _)`      |
//!
//! While a sysid is in conflict, nothing but the A-26 emergency commands goes to it, to every link
//! that hears it, and the manager asks for AUTOPILOT_VERSION every [`PROBE_EVERY`]. The answer
//! window counts from the later of a board's last answer and the start of the conflict.
//!
//! While one board is kept, the dropped one may still be on the air, and a board id carries no
//! proof. So the kept state is an allow-list: a normal command goes only on a link whose last
//! AUTOPILOT_VERSION named the kept board. A link that stops hearing the sysid forgets what it
//! reported, so a link that comes back, or one heard for the first time, carries nothing until it
//! names the kept board again. An emergency command still goes to every link that hears the
//! sysid, and only an ACK from an allow-listed link answers it cleanly. A kept board that is no
//! longer heard stays kept until an administrator moves the trust or the sysid is silent
//! everywhere, so a board that was dropped never takes over by itself.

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

/// What the identity rule lets a send to one sysid use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gate {
    /// No board was dropped or chosen: every link that hears the sysid.
    Open,
    /// Two boards answer: emergency commands only, to every link, never answered cleanly.
    Conflict,
    /// One board is kept. Normal commands use only these links, and only their ACKs answer an
    /// emergency command cleanly.
    Kept(BTreeSet<LinkId>),
}

impl Gate {
    /// Whether a normal command may go on `link`.
    pub fn allows(&self, link: LinkId) -> bool {
        match self {
            Self::Open => true,
            Self::Conflict => false,
            Self::Kept(links) => links.contains(&link),
        }
    }
}

#[derive(Debug, Clone)]
struct Seen {
    board: BoardId,
    signed: bool,
    /// Links the board was heard on that still hear the sysid.
    links: BTreeSet<LinkId>,
    last_answer: Instant,
}

impl Seen {
    fn new(evidence: &Evidence) -> Self {
        Self {
            board: evidence.board,
            signed: evidence.signed,
            links: BTreeSet::from([evidence.link]),
            last_answer: evidence.at,
        }
    }

    fn heard(&mut self, evidence: &Evidence) {
        self.links.insert(evidence.link);
        self.signed |= evidence.signed;
        self.last_answer = evidence.at;
    }
}

/// Who kept a board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keeper {
    /// The other board was dropped by the rules: silence, link loss, or a signature.
    Rule,
    /// An administrator trusts it. Evidence of any other board never starts a conflict.
    Admin,
}

#[derive(Debug, Clone)]
enum Phase {
    Open(Option<Seen>),
    Conflict { boards: [Seen; 2], since: Instant },
    Kept { board: Seen, by: Keeper },
}

impl Phase {
    fn seen(&self) -> impl Iterator<Item = &Seen> {
        let (first, second) = match self {
            Self::Open(seen) => (seen.as_ref(), None),
            Self::Conflict { boards: [a, b], .. } => (Some(a), Some(b)),
            Self::Kept { board, .. } => (Some(board), None),
        };
        first.into_iter().chain(second)
    }

    /// The phase after `evidence`, which the signed-route rule already let through.
    fn reported(self, evidence: &Evidence) -> Self {
        match self {
            Self::Open(None) => Self::Open(Some(Seen::new(evidence))),
            Self::Open(Some(mut seen)) if seen.board == evidence.board => {
                seen.heard(evidence);
                Self::Open(Some(seen))
            }
            Self::Open(Some(seen)) => Self::conflict(seen, evidence),
            Self::Conflict { mut boards, since } => {
                if let Some(seen) = boards.iter_mut().find(|s| s.board == evidence.board) {
                    seen.heard(evidence);
                }
                Self::Conflict { boards, since }
            }
            Self::Kept { mut board, by } if board.board == evidence.board => {
                board.heard(evidence);
                Self::Kept { board, by }
            }
            Self::Kept {
                board,
                by: Keeper::Rule,
            } if !board.links.is_empty() => Self::conflict(board, evidence),
            kept @ Self::Kept { .. } => kept,
        }
    }

    fn conflict(first: Seen, evidence: &Evidence) -> Self {
        Self::Conflict {
            boards: [first, Seen::new(evidence)],
            since: evidence.at,
        }
    }

    /// The phase once only the boards `stays` accepts count. A conflict left with one board keeps
    /// it; one left with none, or an open phase that loses its board, is open again.
    fn filtered(self, stays: impl Fn(&Seen) -> bool) -> Self {
        match self {
            Self::Open(Some(seen)) if !stays(&seen) => Self::Open(None),
            Self::Conflict { boards, since } => {
                let [a, b] = boards;
                match (stays(&a), stays(&b)) {
                    (true, true) => Self::Conflict {
                        boards: [a, b],
                        since,
                    },
                    (true, false) => Self::kept(a),
                    (false, true) => Self::kept(b),
                    (false, false) => Self::Open(None),
                }
            }
            other => other,
        }
    }

    fn kept(board: Seen) -> Self {
        Self::Kept {
            board,
            by: Keeper::Rule,
        }
    }
}

#[derive(Debug)]
struct Record {
    phase: Phase,
    /// The board each link that hears the sysid last reported, whatever the phase.
    reports: BTreeMap<LinkId, BoardId>,
}

impl Record {
    fn gate(&self) -> Gate {
        match &self.phase {
            Phase::Open(_) => Gate::Open,
            Phase::Conflict { .. } => Gate::Conflict,
            Phase::Kept { board, .. } => Gate::Kept(
                self.reports
                    .iter()
                    .filter(|(_, reported)| **reported == board.board)
                    .map(|(link, _)| *link)
                    .collect(),
            ),
        }
    }

    /// Applies `change` to the phase.
    fn step(&mut self, change: impl FnOnce(Phase) -> Phase) {
        let phase = std::mem::replace(&mut self.phase, Phase::Open(None));
        self.phase = change(phase);
    }
}

#[derive(Debug, Default)]
pub(crate) struct Identities {
    vehicles: BTreeMap<Sysid, Record>,
    next_probe: Option<Instant>,
}

impl Identities {
    /// Records a board id heard for `sysid`. The caller passes only evidence from a route
    /// candidate. `signed_route` says the sysid has a signed candidate: unsigned evidence then
    /// only updates what its link reported. True when this makes the sysid conflict.
    pub fn observe(&mut self, sysid: Sysid, evidence: Evidence, signed_route: bool) -> bool {
        let record = self.vehicles.entry(sysid).or_insert(Record {
            phase: Phase::Open(None),
            reports: BTreeMap::new(),
        });
        if signed_route && !evidence.signed {
            // Unsigned, it never puts its link on the allow-list. Naming another board than the
            // link last did, it still takes the link off.
            if record.reports.get(&evidence.link) != Some(&evidence.board) {
                record.reports.remove(&evidence.link);
            }
            return false;
        }
        record.reports.insert(evidence.link, evidence.board);
        let was_conflict = matches!(record.phase, Phase::Conflict { .. });
        if signed_route {
            record.step(|phase| phase.filtered(|seen| seen.signed));
        }
        record.step(|phase| phase.reported(&evidence));
        let started = !was_conflict && matches!(record.phase, Phase::Conflict { .. });
        if started {
            self.next_probe = Some(evidence.at);
        }
        started
    }

    /// The sysid gained a signed route: unsigned evidence no longer counts.
    pub fn signed_route(&mut self, sysid: Sysid) {
        if let Some(record) = self.vehicles.get_mut(&sysid) {
            record.step(|phase| phase.filtered(|seen| seen.signed));
        }
    }

    /// `link` stopped hearing the sysid. It forgets what it reported, and a board heard on no
    /// remaining link no longer counts.
    pub fn link_lost(&mut self, sysid: Sysid, link: LinkId) {
        let Some(record) = self.vehicles.get_mut(&sysid) else {
            return;
        };
        record.reports.remove(&link);
        record.step(|mut phase| {
            match &mut phase {
                Phase::Open(seen) => seen.iter_mut().for_each(|s| _ = s.links.remove(&link)),
                Phase::Conflict { boards, .. } => {
                    boards.iter_mut().for_each(|s| _ = s.links.remove(&link));
                }
                Phase::Kept { board, .. } => _ = board.links.remove(&link),
            }
            phase.filtered(|seen| !seen.links.is_empty())
        });
    }

    /// Keeps the sysids `heard` says some link still hears, and every kept board. A kept board
    /// outlives silence so that a radio outage on every link never hands the dropped board the
    /// vehicle; only an administrator moves it.
    /// Drops every record of `sysid`, a kept board included.
    pub fn forget(&mut self, sysid: Sysid) {
        self.vehicles.remove(&sysid);
    }

    pub fn retain(&mut self, heard: impl Fn(Sysid) -> bool) {
        self.vehicles
            .retain(|sysid, record| heard(*sysid) || matches!(record.phase, Phase::Kept { .. }));
    }

    /// Trusts `board` as `sysid`. False when no link that still hears the sysid reported it.
    pub fn acknowledge(&mut self, sysid: Sysid, board: BoardId, now: Instant) -> bool {
        let Some(record) = self.vehicles.get_mut(&sysid) else {
            return false;
        };
        let links: BTreeSet<LinkId> = record
            .reports
            .iter()
            .filter(|(_, reported)| **reported == board)
            .map(|(link, _)| *link)
            .collect();
        let known = record
            .phase
            .seen()
            .find(|seen| seen.board == board)
            .cloned();
        let seen = match known {
            Some(mut seen) if !seen.links.is_empty() => {
                seen.links.extend(links);
                seen
            }
            _ if !links.is_empty() => Seen {
                board,
                signed: false,
                links,
                last_answer: now,
            },
            _ => return false,
        };
        record.phase = Phase::Kept {
            board: seen,
            by: Keeper::Admin,
        };
        true
    }

    /// When the sysids in conflict are next asked for AUTOPILOT_VERSION.
    pub fn next_probe(&self) -> Option<Instant> {
        self.next_probe
    }

    /// Keeps the one board that answered within the window where only one did, and returns the
    /// sysids still in conflict, which the caller asks for AUTOPILOT_VERSION again.
    pub fn probe(&mut self, now: Instant) -> BTreeSet<Sysid> {
        for record in self.vehicles.values_mut() {
            let Phase::Conflict { since, .. } = record.phase else {
                continue;
            };
            let answering = |seen: &Seen| {
                now.saturating_duration_since(since.max(seen.last_answer)) < ANSWER_WINDOW
            };
            if record.phase.seen().any(answering) {
                record.step(|phase| phase.filtered(answering));
            }
        }
        let conflicted = self.conflicted();
        self.next_probe = (!conflicted.is_empty()).then_some(now + PROBE_EVERY);
        conflicted
    }

    pub fn gate(&self, sysid: Sysid) -> Gate {
        self.vehicles.get(&sysid).map_or(Gate::Open, Record::gate)
    }

    pub fn state(&self, sysid: Sysid) -> IdentityState {
        let Some(record) = self.vehicles.get(&sysid) else {
            return IdentityState::Ok;
        };
        match (&record.phase, record.gate()) {
            (Phase::Conflict { boards, .. }, _) => IdentityState::Conflict {
                links: boards
                    .iter()
                    .flat_map(|seen| seen.links.iter().copied())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            },
            (Phase::Kept { board, .. }, Gate::Kept(routable)) => IdentityState::Restricted {
                kept: board.board,
                routable: routable.into_iter().collect(),
            },
            _ => IdentityState::Ok,
        }
    }

    /// The boards that count for `sysid`: two during a conflict, the kept one, or the one heard.
    pub fn boards(&self, sysid: Sysid) -> Vec<BoardId> {
        self.vehicles.get(&sysid).map_or_else(Vec::new, |record| {
            record.phase.seen().map(|seen| seen.board).collect()
        })
    }

    /// During a conflict, each link that still hears the sysid and was heard naming only one of
    /// the two boards, with that board. Empty outside a conflict (issue #130).
    pub fn sole_boards(&self, sysid: Sysid) -> BTreeMap<LinkId, BoardId> {
        let Some(Phase::Conflict { boards: [a, b], .. }) =
            self.vehicles.get(&sysid).map(|record| &record.phase)
        else {
            return BTreeMap::new();
        };
        fn only<'a>(
            seen: &'a Seen,
            other: &'a Seen,
        ) -> impl Iterator<Item = (LinkId, BoardId)> + 'a {
            seen.links
                .difference(&other.links)
                .map(|link| (*link, seen.board))
        }
        only(a, b).chain(only(b, a)).collect()
    }

    pub fn conflicted(&self) -> BTreeSet<Sysid> {
        self.vehicles
            .iter()
            .filter(|(_, record)| matches!(record.phase, Phase::Conflict { .. }))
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

    fn kept(links: &[LinkId]) -> Gate {
        Gate::Kept(links.iter().copied().collect())
    }

    #[test]
    fn same_board_on_two_links_is_failover_two_boards_conflict() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let mut identities = Identities::default();
        assert!(!identities.observe(sysid, seen(a, 1, false), false));
        assert!(!identities.observe(sysid, seen(b, 1, false), false));
        assert_eq!(identities.state(sysid), IdentityState::Ok);
        assert_eq!(identities.gate(sysid), Gate::Open);
        assert!(identities.observe(sysid, seen(a, 2, false), false));
        assert!(
            !identities.observe(sysid, seen(a, 2, false), false),
            "declared once"
        );
        assert_eq!(
            identities.state(sysid),
            IdentityState::Conflict { links: vec![a, b] }
        );
        assert_eq!(identities.gate(sysid), Gate::Conflict);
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
        assert_eq!(
            identities.gate(sysid),
            kept(&[b]),
            "board 2 is kept; c named board 3"
        );
        identities.link_lost(sysid, b);
        assert_eq!(
            identities.state(sysid),
            IdentityState::Restricted {
                kept: BoardId::Uid(2),
                routable: vec![]
            },
            "the kept board stays kept while the sysid is heard"
        );
        identities.observe(sysid, seen(c, 3, false), false);
        assert_eq!(
            identities.gate(sysid),
            kept(&[]),
            "a board that is not heard any more cannot be in conflict"
        );
    }

    #[test]
    fn an_open_board_that_goes_quiet_is_forgotten() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let mut identities = Identities::default();
        identities.observe(sysid, seen(a, 1, false), false);
        identities.link_lost(sysid, a);
        assert!(identities.boards(sysid).is_empty());
        assert!(!identities.observe(sysid, seen(b, 2, false), false));
        assert_eq!(identities.gate(sysid), Gate::Open);
    }

    #[test]
    fn a_board_silent_for_the_answer_window_while_another_answers_is_dropped() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let start = Instant::now();
        let mut identities = Identities::default();
        identities.observe(sysid, seen_at(a, 1, false, start), false);
        assert!(identities.observe(sysid, seen_at(b, 2, false, start), false));
        assert_eq!(identities.next_probe(), Some(start), "asked at once");
        let almost = start + ANSWER_WINDOW - Duration::from_millis(1);
        identities.observe(sysid, seen_at(a, 1, false, almost), false);
        assert_eq!(identities.probe(almost), BTreeSet::from([sysid]));
        assert_eq!(identities.next_probe(), Some(almost + PROBE_EVERY));
        let silent = start + ANSWER_WINDOW;
        assert!(identities.probe(silent).is_empty());
        assert_eq!(identities.boards(sysid), vec![BoardId::Uid(1)]);
        assert_eq!(identities.gate(sysid), kept(&[a]));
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
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let now = Instant::now();
        let mut identities = Identities::default();
        identities.observe(sysid, seen(a, 1, false), false);
        identities.observe(sysid, seen(b, 2, false), false);
        assert!(!identities.acknowledge(sysid, BoardId::Uid(3), now));
        assert_eq!(identities.gate(sysid), Gate::Conflict);
        assert!(identities.acknowledge(sysid, BoardId::Uid(2), now));
        assert_eq!(identities.gate(sysid), kept(&[b]));
        assert!(!identities.observe(sysid, seen(a, 1, false), false));
        assert_eq!(identities.boards(sysid), vec![BoardId::Uid(2)]);
        identities.observe(sysid, seen(b, 1, false), false);
        assert_eq!(
            identities.gate(sysid),
            kept(&[]),
            "a link that names another board leaves the allow-list"
        );
        assert!(
            identities.acknowledge(sysid, BoardId::Uid(1), now),
            "trust moves to a board heard now"
        );
        assert_eq!(identities.gate(sysid), kept(&[a, b]));
    }

    #[test]
    fn trust_moves_only_to_a_board_a_live_link_reported() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let now = Instant::now();
        let mut identities = Identities::default();
        identities.observe(sysid, seen(a, 1, false), false);
        identities.observe(sysid, seen(b, 2, false), false);
        identities.acknowledge(sysid, BoardId::Uid(1), now);
        identities.link_lost(sysid, b);
        assert!(
            !identities.acknowledge(sysid, BoardId::Uid(2), now),
            "board 2 is no longer heard"
        );
        identities.link_lost(sysid, a);
        assert!(
            !identities.acknowledge(sysid, BoardId::Uid(1), now),
            "nor is the trusted board"
        );
        identities.observe(sysid, seen(b, 2, false), false);
        assert!(identities.acknowledge(sysid, BoardId::Uid(2), now));
        assert_eq!(identities.gate(sysid), kept(&[b]));
    }

    #[test]
    fn the_allow_list_is_the_links_whose_last_report_names_the_kept_board() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b, c) = (LinkId::new(1), LinkId::new(2), LinkId::new(3));
        let start = Instant::now();
        let mut identities = Identities::default();
        identities.observe(sysid, seen_at(a, 2, false, start), false);
        identities.observe(sysid, seen_at(c, 2, false, start), false);
        identities.observe(sysid, seen_at(b, 1, false, start), false);
        identities.observe(sysid, seen_at(c, 1, false, start), false);
        let late = start + ANSWER_WINDOW;
        identities.observe(sysid, seen_at(b, 1, false, late), false);
        identities.probe(late);
        assert_eq!(identities.gate(sysid), kept(&[b, c]));
        identities.link_lost(sysid, b);
        identities.link_lost(sysid, c);
        identities.retain(|_| true);
        assert_eq!(
            identities.gate(sysid),
            kept(&[]),
            "the allow-list outlives the kept board's links"
        );
        identities.observe(sysid, seen_at(c, 2, false, late), false);
        assert_eq!(identities.gate(sysid), kept(&[]), "c came back as board 2");
        identities.observe(sysid, seen_at(a, 1, false, late), false);
        assert_eq!(identities.gate(sysid), kept(&[a]));
        identities.retain(|_| false);
        assert_eq!(
            identities.gate(sysid),
            kept(&[a]),
            "silence everywhere does not forget the kept board"
        );
    }

    #[test]
    fn the_other_board_answering_while_the_kept_one_is_heard_is_a_new_conflict() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let start = Instant::now();
        let mut identities = Identities::default();
        identities.observe(sysid, seen_at(a, 1, false, start), false);
        identities.observe(sysid, seen_at(b, 2, false, start), false);
        let first = start + ANSWER_WINDOW;
        identities.observe(sysid, seen_at(b, 2, false, first), false);
        identities.probe(first);
        assert_eq!(identities.gate(sysid), kept(&[b]));
        assert!(identities.observe(sysid, seen_at(a, 1, false, first), false));
        let second = first + ANSWER_WINDOW;
        identities.observe(sysid, seen_at(a, 1, false, second), false);
        identities.probe(second);
        assert_eq!(identities.boards(sysid), vec![BoardId::Uid(1)]);
        assert_eq!(
            identities.gate(sysid),
            kept(&[a]),
            "board 1 is kept now, so its link carries commands again"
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
        assert_eq!(identities.gate(sysid), Gate::Conflict);
        identities.signed_route(sysid);
        assert_eq!(
            identities.gate(sysid),
            Gate::Open,
            "a signed route discards unsigned evidence"
        );
        assert!(identities.boards(sysid).is_empty());
    }

    #[test]
    fn signed_evidence_drops_unsigned_boards_and_stays_signed() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let mut identities = Identities::default();
        identities.observe(sysid, seen(a, 1, true), false);
        identities.observe(sysid, seen(b, 2, false), false);
        assert_eq!(identities.gate(sysid), Gate::Conflict);
        identities.observe(sysid, seen(a, 1, true), true);
        assert_eq!(
            identities.gate(sysid),
            kept(&[a]),
            "signed evidence on a signed route discards the unsigned board"
        );
        identities.observe(sysid, seen(b, 1, false), false);
        identities.signed_route(sysid);
        assert_eq!(
            identities.boards(sysid),
            vec![BoardId::Uid(1)],
            "one unsigned report of a signed board does not unsign it"
        );
        assert_eq!(identities.gate(sysid), kept(&[a, b]));
    }

    #[test]
    fn on_a_signed_route_only_signed_reports_put_a_link_on_the_allow_list() {
        let sysid = Sysid::new(5).unwrap();
        let (a, b) = (LinkId::new(1), LinkId::new(2));
        let mut identities = Identities::default();
        identities.observe(sysid, seen(a, 1, true), true);
        identities.observe(sysid, seen(b, 1, false), true);
        assert!(identities.acknowledge(sysid, BoardId::Uid(1), Instant::now()));
        assert_eq!(
            identities.gate(sysid),
            kept(&[a]),
            "b named the kept board only unsigned"
        );
        identities.observe(sysid, seen(b, 1, true), true);
        assert_eq!(identities.gate(sysid), kept(&[a, b]));
        identities.observe(sysid, seen(b, 1, false), true);
        assert_eq!(
            identities.gate(sysid),
            kept(&[a, b]),
            "an unsigned report of the same board changes nothing"
        );
        assert!(!identities.observe(sysid, seen(b, 2, false), true));
        assert_eq!(
            identities.gate(sysid),
            kept(&[a]),
            "an unsigned report moves no state, but takes b off when it names another board"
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
