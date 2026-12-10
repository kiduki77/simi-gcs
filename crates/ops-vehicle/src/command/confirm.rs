//! Confirming from telemetry a command the link has no clean ACK for (spec A-19, A-26). A frame
//! lost on the way back leaves a vehicle that carried out the command and a GCS that heard
//! nothing, but the vehicle's own reports still show what it did.
//!
//! The requested mode or armed state confirms the command when the latest report inside
//! [`CONFIRM_WINDOW`] shows it, that report came after the send, the identity and link epoch are
//! still those of the send, and the vehicle showed another, fresh, trusted state just before the
//! send. A vehicle already in the requested state proves nothing. A report of a third mode, such
//! as a failsafe RTL, is reported as that mode. Anything else leaves the link's own result.

use std::future::Future;
use std::pin::pin;
use std::time::{Duration, Instant};

use ops_api::{Armed, ArmedBasis, FleetSnapshot, IdentityState, LinkEpoch, Sysid, VehicleSnapshot};
use simi_mavlink::{FlightMode, Mode, ModeCategory, SettableMode};
use tokio::sync::watch;

use crate::command::issue::{AckGap, Confirmation, IssueError};
use crate::command::types::Command;
use crate::fresh::fresh_value;

/// How long after the send a report may confirm a command. The link's ACK deadline is as long.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(3);

/// Whether a report stamped `at` may confirm a command sent at `sent_at`. Both ends count.
pub(super) fn in_window(sent_at: Instant, at: Instant) -> bool {
    at >= sent_at && at <= sent_at + CONFIRM_WINDOW
}

/// What a command asks the vehicle to become.
#[derive(Debug, Clone, Copy)]
enum Change {
    /// `before` is the mode the vehicle showed just before the send.
    Mode {
        target: Target,
        before: Mode,
    },
    Armed(Armed),
}

/// The mode a mode command puts the vehicle in. Return and land are kinds of mode: SMART_RTL is
/// a return too.
#[derive(Debug, Clone, Copy)]
enum Target {
    Category(ModeCategory),
    Mode(&'static FlightMode),
}

impl Target {
    fn of(vehicle: &VehicleSnapshot, command: &Command) -> Option<Self> {
        let table = || vehicle.profile.mode_table();
        let mode = |settable: Option<SettableMode>| settable.map(|m| Self::Mode(m.mode()));
        match command {
            Command::Rtl => Some(Self::Category(ModeCategory::Return)),
            Command::Land => Some(Self::Category(ModeCategory::Landing)),
            Command::SetMode { mode: name } => mode(table()?.settable(name.as_str())),
            Command::Pause => mode(table()?.hold()),
            Command::Continue => mode(table()?.resume()),
            _ => None,
        }
    }

    fn matches(self, mode: Mode) -> bool {
        match self {
            Self::Category(category) => mode.category() == Some(category),
            Self::Mode(target) => mode.name() == Some(target.name()),
        }
    }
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
    change: Change,
    identity: IdentityState,
    epoch: LinkEpoch,
    sent_at: Instant,
    fleet: watch::Receiver<FleetSnapshot>,
    /// The latest report inside the window, from the identity and epoch of the send.
    shown: Option<Shown>,
    /// The identity or link epoch changed, so whose reports these are cannot be told.
    untrusted: bool,
    fleet_open: bool,
}

impl Witness {
    /// `None` when telemetry cannot confirm `command`: it changes no mode or armed state (a speed
    /// change, a move), the identity is not trusted, the state before the send is unknown or
    /// stale, or the vehicle is already in the requested state.
    pub(crate) fn before_send(
        fleet: watch::Receiver<FleetSnapshot>,
        before: &VehicleSnapshot,
        command: &Command,
        sent_at: Instant,
    ) -> Option<Self> {
        if !before.identity.observations_trusted() {
            return None;
        }
        let change = match command {
            Command::Arm => Change::Armed(Armed::Armed),
            Command::Disarm => Change::Armed(Armed::Disarmed),
            _ => {
                let target = Target::of(before, command)?;
                let mode = *fresh_value(&before.mode, sent_at)?;
                Change::Mode {
                    target,
                    before: mode,
                }
            }
        };
        let already = match change {
            Change::Mode { target, before } => target.matches(before),
            Change::Armed(target) => fresh_value(&before.armed, sent_at)?.0 == target,
        };
        (!already).then(|| Self {
            sysid: before.sysid,
            change,
            identity: before.identity.clone(),
            epoch: before.link_epoch,
            sent_at,
            fleet,
            shown: None,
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
    /// unless the requested state or a changed identity decides it first. A closed fleet ends the
    /// wait with what it last showed.
    pub(crate) async fn verdict(mut self, gap: AckGap) -> Result<Confirmation, IssueError> {
        self.look();
        let deadline = tokio::time::Instant::from_std(self.sent_at + CONFIRM_WINDOW);
        while !self.untrusted && self.shown != Some(Shown::Requested) && self.fleet_open {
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
            return;
        };
        if vehicle.identity != self.identity || vehicle.link_epoch != self.epoch {
            self.untrusted = true;
        }
        if let Some(shown) = self.shown_by(vehicle) {
            self.shown = Some(shown);
        }
    }

    /// What `vehicle`'s latest report shows, if it came inside the window.
    fn shown_by(&self, vehicle: &VehicleSnapshot) -> Option<Shown> {
        let in_window = |at: Instant| in_window(self.sent_at, at);
        match self.change {
            Change::Mode { target, before } => {
                let mode = *vehicle.mode.value()?;
                if !in_window(vehicle.mode.at()?.mono) {
                    return None;
                }
                Some(if target.matches(mode) {
                    Shown::Requested
                } else if mode == before {
                    Shown::Unchanged
                } else {
                    Shown::Other(mode)
                })
            }
            Change::Armed(target) => {
                let (armed, basis) = *vehicle.armed.value()?;
                if basis != ArmedBasis::Telemetry || !in_window(vehicle.armed.at()?.mono) {
                    return None;
                }
                Some(if armed == target {
                    Shown::Requested
                } else {
                    Shown::Unchanged
                })
            }
        }
    }
}
