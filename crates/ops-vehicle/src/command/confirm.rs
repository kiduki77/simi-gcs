//! Confirming from telemetry a command the link has no clean ACK for (spec A-19, A-26). A frame
//! lost on the way back leaves a vehicle that carried out the command and a GCS that heard
//! nothing, but the vehicle's own reports still show what it did.
//!
//! [`Proof::of`] decides per verb what a report can show: a mode, the armed bit, or PX4's
//! TAKEOFF mode for a takeoff. The requested state confirms the command when the latest report
//! inside [`CONFIRM_WINDOW`] shows it, that report came after the send, the identity, link epoch
//! and fleet membership are still those of the send, and the vehicle showed another, fresh,
//! trusted state just before the send. A vehicle already in the requested state proves nothing.
//! A report of a third mode, such as a failsafe RTL, is reported as that mode. Anything else
//! leaves the link's own result.

use std::future::Future;
use std::pin::pin;
use std::time::{Duration, Instant};

use ops_api::{Armed, ArmedBasis, FleetSnapshot, IdentityState, LinkEpoch, Sysid, VehicleSnapshot};
use simi_mavlink::{FlightMode, Mode, ModeCategory, ModeTable, SettableMode};
use tokio::sync::watch;

use crate::command::issue::{AckGap, Confirmation, IssueError};
use crate::command::types::Command;
use crate::fresh::fresh_value;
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

/// The proof anchored to the state the vehicle showed just before the send.
#[derive(Debug, Clone, Copy)]
enum Anchored {
    Mode {
        target: Target,
        before: Mode,
    },
    Armed(Armed),
    TakeoffMode {
        takeoff: &'static FlightMode,
        hold: &'static FlightMode,
        before: Mode,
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

/// What a report inside the window showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    Requested,
    /// What the vehicle showed before the send.
    Unchanged,
    /// A mode neither requested nor shown before the send.
    Other(Mode),
}

/// Reads the vehicle's reports while a command is out and after the link gave up on its ACK.
pub(crate) struct Witness {
    sysid: Sysid,
    anchored: Anchored,
    identity: IdentityState,
    epoch: LinkEpoch,
    sent_at: Instant,
    fleet: watch::Receiver<FleetSnapshot>,
    /// The latest report inside the window, from the identity and epoch of the send.
    shown: Option<Shown>,
    /// A report inside the window showed the requested state, whatever came after it.
    ever_requested: bool,
    /// The identity or link epoch changed, or the vehicle left the fleet, so whose reports these
    /// are cannot be told.
    untrusted: bool,
    fleet_open: bool,
}

impl Witness {
    /// `None` when telemetry cannot confirm `command`: its verb has no proof, the identity is not
    /// trusted, the state before the send is unknown or stale, or the vehicle is already in the
    /// requested state. A takeoff also needs the vehicle armed on the ground.
    pub(crate) fn before_send(
        fleet: watch::Receiver<FleetSnapshot>,
        before: &VehicleSnapshot,
        command: &Command,
        sent_at: Instant,
    ) -> Option<Self> {
        if !before.identity.observations_trusted() {
            return None;
        }
        let table = before.profile.mode_table()?;
        let mode = || fresh_value(&before.mode, sent_at).copied();
        let anchored = match Proof::of(command, table)? {
            Proof::Mode(target) => {
                let before = mode().filter(|&mode| !target.matches(mode))?;
                Anchored::Mode { target, before }
            }
            Proof::Armed(target) => {
                let (armed, _) = fresh_value(&before.armed, sent_at)?;
                (*armed != target).then_some(Anchored::Armed(target))?
            }
            Proof::Takeoff(takeoff) => {
                let (armed, _) = fresh_value(&before.armed, sent_at)?;
                let altitude = fresh_value(&before.altitude, sent_at)?;
                if *armed != Armed::Armed || altitude.above_home_m > AIRBORNE_ALT_M {
                    return None;
                }
                Anchored::TakeoffMode {
                    takeoff,
                    hold: table.hold()?.mode(),
                    before: mode().filter(|&mode| !is(mode, takeoff))?,
                }
            }
            Proof::None(reason) => {
                tracing::trace!(?reason, verb = ?command.verb(), "no telemetry proof");
                return None;
            }
        };
        Some(Self {
            sysid: before.sysid,
            anchored,
            identity: before.identity.clone(),
            epoch: before.link_epoch,
            sent_at,
            fleet,
            shown: None,
            ever_requested: false,
            untrusted: false,
            fleet_open: true,
        })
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
            }
        }
    }

    /// How a command the link answered with `gap` ends. Reads reports until the window ends,
    /// unless the requested state or a changed identity decides it first, or `wait` decides at
    /// the answer. A closed fleet ends the wait with what it last showed.
    pub(crate) async fn verdict(
        mut self,
        gap: AckGap,
        wait: VerdictWait,
    ) -> Result<Confirmation, IssueError> {
        self.look();
        let waits = !(wait == VerdictWait::AtAnswer && gap == AckGap::NoAck);
        let deadline = tokio::time::Instant::from_std(self.sent_at + CONFIRM_WINDOW);
        while waits && !self.untrusted && self.shown != Some(Shown::Requested) && self.fleet_open {
            match tokio::time::timeout_at(deadline, self.fleet.changed()).await {
                Err(_) => break,
                Ok(Ok(())) => self.look(),
                Ok(Err(_)) => self.fleet_open = false,
            }
        }
        match self.shown.filter(|_| !self.untrusted) {
            Some(Shown::Requested) => Ok(Confirmation::Telemetry { ack: gap }),
            Some(Shown::Other(mode)) => Err(IssueError::OtherMode { ack: gap, mode }),
            Some(Shown::Unchanged) | None => Err(IssueError::Send(gap.error())),
        }
    }

    fn look(&mut self) {
        let fleet = self.fleet.borrow_and_update().clone();
        let Some(vehicle) = fleet.get(&self.sysid) else {
            self.untrusted = true;
            return;
        };
        if vehicle.identity != self.identity || vehicle.link_epoch != self.epoch {
            self.untrusted = true;
        }
        if let Some(shown) = self.shown_by(vehicle) {
            self.ever_requested |= shown == Shown::Requested;
            self.shown = Some(shown);
        }
    }

    /// What `vehicle`'s latest report shows, if it came inside the window.
    fn shown_by(&self, vehicle: &VehicleSnapshot) -> Option<Shown> {
        let in_window = |at: Instant| in_window(self.sent_at, at);
        let mode = || {
            let mode = *vehicle.mode.value()?;
            in_window(vehicle.mode.at()?.mono).then_some(mode)
        };
        Some(match self.anchored {
            Anchored::Mode { target, before } => {
                let mode = mode()?;
                if target.matches(mode) {
                    Shown::Requested
                } else if mode == before {
                    Shown::Unchanged
                } else {
                    Shown::Other(mode)
                }
            }
            Anchored::Armed(target) => {
                let (armed, basis) = *vehicle.armed.value()?;
                if basis != ArmedBasis::Telemetry || !in_window(vehicle.armed.at()?.mono) {
                    return None;
                }
                if armed == target {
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
                let mode = mode()?;
                if is(mode, takeoff) || (is(mode, hold) && self.shown == Some(Shown::Requested)) {
                    Shown::Requested
                } else if mode == before && !self.ever_requested {
                    Shown::Unchanged
                } else {
                    Shown::Other(mode)
                }
            }
        })
    }
}
