//! Confirming from telemetry a command the link has no clean ACK for (spec A-19, A-26). A frame
//! lost on the way back leaves a vehicle that carried out the command and a GCS that heard
//! nothing, but the vehicle's own reports still show what it did.
//!
//! [`Proof::of`] decides per verb what a report can show: a mode, the armed bit, or PX4's
//! TAKEOFF mode for a takeoff. The witness reads each link's own autopilot HEARTBEATs
//! ([`crate::heard`]), never the merged snapshot, so a slow link's old report neither hides a
//! state the vehicle already held nor confirms alone (issue #119). Every counted link fresh at the
//! send must show another state than the requested one. The command is confirmed when every one
//! of those links reported inside [`CONFIRM_WINDOW`] and every counted link that reported shows
//! the requested state, or when the window ends and the links that reported agree on it. Links
//! that agree on a third mode, such as a failsafe RTL, report that mode. The identity, sole
//! boards, link epoch and fleet membership must stay those of the send. During an identity
//! conflict rtl and land are confirmed only when both boards, each on a link only it was heard
//! on, show the requested mode twice in a row, and no link heard at the send is left out (issue
//! #130). Anything else leaves the link's own result.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::pin;
use std::time::{Duration, Instant};

use ops_api::{
    Armed, ArmedBasis, BoardId, FleetSnapshot, IdentityState, LinkEpoch, LinkId, Sysid,
    VehicleSnapshot, VehicleStates,
};
use simi_mavlink::{FlightMode, Mode, ModeCategory, ModeTable, SettableMode};
use tokio::sync::watch;

use crate::command::issue::{AckGap, Confirmation, IssueError};
use crate::command::types::Command;
use crate::fleet::{Fleet, telemetry_counts};
use crate::fresh::{STALE_AFTER, fresh_value};
use crate::heard::{Beat, Heard, LinkBeats};
use crate::status::AIRBORNE_ALT_M;

/// How long after the send a report may confirm a command: the link's 3 s ACK deadline, one
/// HEARTBEAT period, and 0.5 s for latency, so the effect of the link's last copy at 2 s still
/// shows with one HEARTBEAT lost after it.
pub const CONFIRM_WINDOW: Duration = Duration::from_millis(4_500);

/// Whether a report stamped `at` may confirm a command sent at `sent_at`. Both ends count.
pub(super) fn in_window(sent_at: Instant, at: Instant) -> bool {
    at >= sent_at && at <= sent_at + CONFIRM_WINDOW
}

/// How long a lost or ambiguous answer waits for telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerdictWait {
    /// Until the requested state shows or the window ends.
    Window,
    /// A `NoAck` is decided from the reports already in when the link answers. Its sender tries
    /// again on its own, so a late report buys nothing. An ambiguous answer can come early and
    /// still waits for the window.
    AtAnswer,
}

/// What the vehicle's reports can show about a command. Decided per verb, with no wildcard, so a
/// new verb does not compile until it is decided.
#[derive(Debug, Clone, Copy)]
enum Proof {
    Mode(Target),
    Armed(Armed),
    /// The firmware's takeoff mode, kept through its hold mode once shown.
    Takeoff(&'static FlightMode),
    None(Unprovable),
}

/// Why telemetry cannot confirm a verb.
#[derive(Debug, Clone, Copy)]
enum Unprovable {
    /// The outcome builds up over longer than the window: a move, a speed, a heading.
    Gradual,
    /// The state it leaves can come from something else too. ArduCopter's mission mode looks the
    /// same after a continue, and its GUIDED climb after another controller's climb.
    NoCleanField,
    /// Payload state is not in the fields the witness reads.
    Payload,
    /// A motor test must never be reported done on inference.
    Never,
}

impl Proof {
    /// `None` when a mode the command names is not in `table`. Validation refuses that first.
    fn of(command: &Command, table: &'static ModeTable) -> Option<Self> {
        let mode = |settable: Option<SettableMode>| {
            settable.map(|mode| Self::Mode(Target::Mode(mode.mode())))
        };
        Some(match command {
            Command::SetMode { mode: name } => return mode(table.settable(name.as_str())),
            Command::Pause => return mode(table.hold()),
            Command::Continue => return mode(table.resume()),
            Command::Rtl => Self::Mode(Target::Category(ModeCategory::Return)),
            Command::Land => Self::Mode(Target::Category(ModeCategory::Landing)),
            Command::Arm => Self::Armed(Armed::Armed),
            Command::Disarm => Self::Armed(Armed::Disarmed),
            Command::Takeoff { .. } => match table.takeoff() {
                Some(takeoff) => Self::Takeoff(takeoff),
                None => Self::None(Unprovable::NoCleanField),
            },
            Command::MissionStart { .. } | Command::SetCurrent { .. } => {
                Self::None(Unprovable::NoCleanField)
            }
            Command::ChangeSpeed { .. }
            | Command::Goto { .. }
            | Command::LandHere { .. }
            | Command::ChangeAltitude { .. }
            | Command::SetYaw { .. }
            | Command::HoldYaw => Self::None(Unprovable::Gradual),
            Command::Capture
            | Command::Gimbal { .. }
            | Command::PointGimbalAt { .. }
            | Command::PointGimbalClear
            | Command::StopTracking => Self::None(Unprovable::Payload),
            Command::MotorTest { .. } | Command::MotorStop { .. } => Self::None(Unprovable::Never),
        })
    }
}

/// The proof anchored to the states the links heard at the send showed just before it.
#[derive(Debug, Clone)]
enum Anchored {
    Mode {
        target: Target,
        before: Vec<Mode>,
    },
    Armed(Armed),
    TakeoffMode {
        takeoff: &'static FlightMode,
        hold: &'static FlightMode,
        before: Vec<Mode>,
    },
}

/// The mode a mode command puts the vehicle in. Return and land are kinds of mode: SMART_RTL is
/// a return too.
#[derive(Debug, Clone, Copy)]
enum Target {
    Category(ModeCategory),
    Mode(&'static FlightMode),
}

impl Target {
    fn matches(self, mode: Mode) -> bool {
        match self {
            Self::Category(category) => mode.category() == Some(category),
            Self::Mode(target) => is(mode, target),
        }
    }
}

fn is(mode: Mode, flight_mode: &FlightMode) -> bool {
    mode.name() == Some(flight_mode.name())
}

/// What one link's latest report inside the window showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    Requested,
    /// A state the links heard at the send showed before it, or in a conflict the requested mode
    /// shown once only.
    Unchanged,
    /// A mode neither requested nor shown before the send.
    Other(Mode),
}

#[derive(Debug, Clone, Copy)]
struct LinkShown {
    shown: Shown,
    /// A report on this link inside the window showed the requested state, whatever came after.
    ever_requested: bool,
}

/// When the links' reports are judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Judged {
    /// Before the window ends, at a lost ACK's answer, once the fleet stops, and always during
    /// an identity conflict.
    Strict,
    /// When the window ends. A link heard at the send that stayed silent is left out.
    WindowEnd,
}

/// What the counted links that reported inside the window say about the command. `None` leaves
/// the link's own answer. Strict: every link heard at the send reported, and every link that
/// reported shows the requested state. At the window's end: the links that reported agree on the
/// requested state or on one other mode.
fn decide(
    shown: &BTreeMap<LinkId, Shown>,
    at_send: &BTreeSet<LinkId>,
    judged: Judged,
) -> Option<Shown> {
    match judged {
        Judged::Strict => {
            let all_reported = at_send.iter().all(|link| shown.contains_key(link));
            (all_reported && shown.values().all(|shown| *shown == Shown::Requested))
                .then_some(Shown::Requested)
        }
        Judged::WindowEnd => {
            let mut values = shown.values().copied();
            let first = values.next()?;
            (first != Shown::Unchanged && values.all(|shown| shown == first)).then_some(first)
        }
    }
}

/// Whether a HEARTBEAT received at `at` still told the state at `sent_at`.
fn fresh_at(at: Instant, sent_at: Instant) -> bool {
    sent_at
        .checked_duration_since(at)
        .is_some_and(|age| age < STALE_AFTER)
}

/// Reads each link's autopilot HEARTBEATs while a command is out and after the link gave up on
/// its ACK (issues #119, #130).
pub(crate) struct Witness {
    sysid: Sysid,
    anchored: Anchored,
    /// The identity and sole boards the router judged the links by at the send.
    identity: IdentityState,
    sole_boards: BTreeMap<LinkId, BoardId>,
    /// The links heard at the send, fresh and counted by the identity rule.
    at_send: BTreeSet<LinkId>,
    epoch: LinkEpoch,
    sent_at: Instant,
    fleet: watch::Receiver<FleetSnapshot>,
    heard: watch::Receiver<Heard>,
    /// The latest report inside the window of each counted link that sent one.
    shown: BTreeMap<LinkId, LinkShown>,
    /// The identity, sole boards or link epoch changed, or the vehicle left the fleet, so whose
    /// reports these are cannot be told.
    untrusted: bool,
    fleet_open: bool,
    heard_open: bool,
}

impl Witness {
    /// `None` when telemetry cannot confirm `command`: its verb has no proof, no counted link is
    /// fresh at the send, or one of them already shows the requested state. A takeoff also needs
    /// the vehicle armed on the ground. During an identity conflict only rtl and land have a
    /// witness, and only when every link heard at the send carries one of the two boards alone.
    pub(crate) fn before_send(
        fleet: &Fleet,
        before: &VehicleSnapshot,
        command: &Command,
        sent_at: Instant,
    ) -> Option<Self> {
        let mut heard = fleet.heard();
        let vehicle = heard.borrow_and_update().get(&before.sysid).cloned()?;
        let conflict = matches!(vehicle.identity, IdentityState::Conflict { .. });
        let counts = |link: LinkId| conflict || telemetry_counts(&vehicle.identity, link);
        let at_send: BTreeMap<LinkId, Beat> = vehicle
            .links
            .iter()
            .filter(|(link, beats)| counts(**link) && fresh_at(beats.latest.at.mono, sent_at))
            .map(|(link, beats)| (*link, beats.latest))
            .collect();
        if at_send.is_empty() {
            return None;
        }
        let table = before.profile.mode_table()?;
        let modes = || at_send.values().map(|beat| beat.mode).collect::<Vec<_>>();
        // An accepted arm or disarm newer than a link's HEARTBEAT tells the state at the send.
        let ack = match (before.armed.value(), before.armed.at()) {
            (Some(&(armed, ArmedBasis::CommandAck)), Some(at)) => Some((armed, at.mono)),
            _ => None,
        };
        let mut armed = at_send.values().map(|beat| match ack {
            Some((armed, at)) if at > beat.at.mono => armed,
            _ => beat.armed,
        });
        let anchored = match Proof::of(command, table)? {
            Proof::Mode(target) => {
                let before = modes();
                if before.iter().any(|&mode| target.matches(mode)) {
                    return None;
                }
                Anchored::Mode { target, before }
            }
            Proof::Armed(target) => armed
                .all(|armed| armed != target)
                .then_some(Anchored::Armed(target))?,
            Proof::Takeoff(takeoff) => {
                let altitude = fresh_value(&before.altitude, sent_at)?;
                if !armed.all(|armed| armed == Armed::Armed)
                    || altitude.above_home_m > AIRBORNE_ALT_M
                {
                    return None;
                }
                let before = modes();
                if before.iter().any(|&mode| is(mode, takeoff)) {
                    return None;
                }
                Anchored::TakeoffMode {
                    takeoff,
                    hold: table.hold()?.mode(),
                    before,
                }
            }
            Proof::None(reason) => {
                tracing::trace!(?reason, verb = ?command.verb(), "no telemetry proof");
                return None;
            }
        };
        if conflict && !Self::both_boards_alone(&anchored, &at_send, &vehicle.sole_boards) {
            return None;
        }
        Some(Self {
            sysid: before.sysid,
            anchored,
            identity: vehicle.identity.clone(),
            sole_boards: vehicle.sole_boards.clone(),
            at_send: at_send.into_keys().collect(),
            epoch: before.link_epoch,
            sent_at,
            fleet: fleet.subscribe(),
            heard,
            shown: BTreeMap::new(),
            untrusted: false,
            fleet_open: true,
            heard_open: true,
        })
    }

    /// Spec A-15, issue #130. In a conflict the mode table may be either board's, so only a mode
    /// category proves anything, and each link heard at the send must carry one board alone, the
    /// two boards both heard.
    fn both_boards_alone(
        anchored: &Anchored,
        at_send: &BTreeMap<LinkId, Beat>,
        sole_boards: &BTreeMap<LinkId, BoardId>,
    ) -> bool {
        let category = matches!(
            anchored,
            Anchored::Mode {
                target: Target::Category(_),
                ..
            }
        );
        let mut boards: Vec<BoardId> = Vec::new();
        for link in at_send.keys() {
            let Some(board) = sole_boards.get(link) else {
                return false;
            };
            if !boards.contains(board) {
                boards.push(*board);
            }
        }
        category && boards.len() == 2
    }

    /// Runs `send`, reading each report that arrives meanwhile, so a report inside the window
    /// counts however late the link answers.
    pub(crate) async fn during<T>(&mut self, send: impl Future<Output = T>) -> T {
        let mut send = pin!(send);
        loop {
            tokio::select! {
                biased;
                done = &mut send => return done,
                changed = self.fleet.changed(), if self.fleet_open => match changed {
                    Ok(()) => self.look(),
                    Err(_) => self.fleet_open = false,
                },
                changed = self.heard.changed(), if self.heard_open => match changed {
                    Ok(()) => self.look(),
                    Err(_) => self.heard_open = false,
                },
            }
        }
    }

    /// How a command the link answered with `gap` ends. Reads reports until the window ends,
    /// unless the links or a changed identity decide it first, or `wait` decides at the answer.
    /// A stopped fleet ends the wait with what it last showed.
    pub(crate) async fn verdict(
        mut self,
        gap: AckGap,
        wait: VerdictWait,
    ) -> Result<Confirmation, IssueError> {
        self.look();
        let waits = !(wait == VerdictWait::AtAnswer && gap == AckGap::NoAck);
        let deadline = tokio::time::Instant::from_std(self.sent_at + CONFIRM_WINDOW);
        let mut judged = Judged::Strict;
        while waits
            && !self.untrusted
            && self.fleet_open
            && self.heard_open
            && self.decided(Judged::Strict).is_none()
        {
            tokio::select! {
                biased;
                changed = self.fleet.changed() => match changed {
                    Ok(()) => self.look(),
                    Err(_) => self.fleet_open = false,
                },
                changed = self.heard.changed() => match changed {
                    Ok(()) => self.look(),
                    Err(_) => self.heard_open = false,
                },
                () = tokio::time::sleep_until(deadline) => {
                    judged = Judged::WindowEnd;
                    break;
                }
            }
        }
        // Decision Q1: in a conflict a link silent after the send is never left out.
        if self.conflict() {
            judged = Judged::Strict;
        }
        match self.decided(judged).filter(|_| !self.untrusted) {
            Some(Shown::Requested) => Ok(Confirmation::Telemetry { ack: gap }),
            Some(Shown::Other(mode)) => Err(IssueError::OtherMode { ack: gap, mode }),
            Some(Shown::Unchanged) | None => Err(IssueError::Send(gap.error())),
        }
    }

    fn conflict(&self) -> bool {
        matches!(self.identity, IdentityState::Conflict { .. })
    }

    /// Whether the identity rule of the send counts reports from `link`.
    fn counts(&self, link: LinkId) -> bool {
        if self.conflict() {
            self.sole_boards.contains_key(&link)
        } else {
            telemetry_counts(&self.identity, link)
        }
    }

    fn decided(&self, judged: Judged) -> Option<Shown> {
        let shown = self
            .shown
            .iter()
            .map(|(link, shown)| (*link, shown.shown))
            .collect();
        decide(&shown, &self.at_send, judged)
    }

    fn look(&mut self) {
        let member = self
            .fleet
            .borrow_and_update()
            .get(&self.sysid)
            .is_some_and(|vehicle| vehicle.link_epoch == self.epoch);
        let vehicle = self.heard.borrow_and_update().get(&self.sysid).cloned();
        let Some(vehicle) = vehicle.filter(|_| member) else {
            self.untrusted = true;
            return;
        };
        if vehicle.identity != self.identity || vehicle.sole_boards != self.sole_boards {
            self.untrusted = true;
        }
        for (link, beats) in &vehicle.links {
            if self.counts(*link) {
                self.read(*link, beats);
            }
        }
    }

    /// Takes `link`'s latest report, if it came inside the window.
    fn read(&mut self, link: LinkId, beats: &LinkBeats) {
        let in_window = |beat: &Beat| in_window(self.sent_at, beat.at.mono);
        if !in_window(&beats.latest) {
            return;
        }
        let prior = self.shown.get(&link).copied();
        let mut shown = self.shown_by(beats.latest, prior);
        // Spec A-15. Two boards' HEARTBEATs may interleave on a link one board's answer was lost
        // on, so in a conflict a link shows the requested mode only twice in a row.
        let twice = beats.previous.is_some_and(|previous| {
            in_window(&previous) && self.shown_by(previous, None) == Shown::Requested
        });
        if self.conflict() && shown == Shown::Requested && !twice {
            shown = Shown::Unchanged;
        }
        let ever_requested =
            prior.is_some_and(|prior| prior.ever_requested) || shown == Shown::Requested;
        self.shown.insert(
            link,
            LinkShown {
                shown,
                ever_requested,
            },
        );
    }

    /// What `beat` shows, after `prior` on the same link.
    fn shown_by(&self, beat: Beat, prior: Option<LinkShown>) -> Shown {
        match &self.anchored {
            Anchored::Mode { target, before } => {
                if target.matches(beat.mode) {
                    Shown::Requested
                } else if before.contains(&beat.mode) {
                    Shown::Unchanged
                } else {
                    Shown::Other(beat.mode)
                }
            }
            Anchored::Armed(target) => {
                if beat.armed == *target {
                    Shown::Requested
                } else {
                    Shown::Unchanged
                }
            }
            // PX4 switches to its hold mode when a takeoff ends in the air, so hold after
            // TAKEOFF still shows the takeoff. Once TAKEOFF showed, the mode before the send is
            // just another mode.
            Anchored::TakeoffMode {
                takeoff,
                hold,
                before,
            } => {
                let mode = beat.mode;
                let was_requested = prior.is_some_and(|prior| prior.shown == Shown::Requested);
                let ever_requested = prior.is_some_and(|prior| prior.ever_requested);
                if is(mode, takeoff) || (is(mode, hold) && was_requested) {
                    Shown::Requested
                } else if before.contains(&mode) && !ever_requested {
                    Shown::Unchanged
                } else {
                    Shown::Other(mode)
                }
            }
        }
    }
}
