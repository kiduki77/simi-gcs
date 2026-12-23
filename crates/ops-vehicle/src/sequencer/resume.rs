//! Spec MIS-26, A-22. The PX4 mission resume (G4-12): a vehicle that landed and disarmed with its
//! mission unfinished flies it again from the item the server judged. The steps go one after the
//! other: the current item (MISSION_SET_CURRENT, confirmed by MISSION_CURRENT), the mission mode
//! when the vehicle is not in it, the arm (confirmed by telemetry) and the mission start. Each
//! goes only while no operator input came since the resume began, and the arm and the mission
//! start only to a vehicle seen in the mission mode. The first step that fails ends the resume;
//! nothing it sent is undone.

use std::time::{Duration, Instant};

use ops_api::{
    Armed, ArmedBasis, FieldGroup, Firmware, Freshness, MissionError, MissionTransfer,
    RejectReason, Sysid, VehicleSnapshot, VehicleStates,
};
use simi_mavlink::{Mode, ModeCategory};

use crate::actor::now;
use crate::command::issue::{CONFIRM_WINDOW, CommandSource, Commander, Internal, IssueError};
use crate::command::lane::InternalKind;
use crate::command::types::{Command, ItemNo, ModeName};
use crate::command::validate;
use crate::fleet::Fleet;
use crate::fresh::fresh_value;
use crate::sequencer::land_here::Generation;

/// How long MISSION_CURRENT may take to show the new item: three periods of the 1 Hz stream, as
/// the old GCS waited.
pub(crate) const SET_CURRENT_CONFIRM: Duration = Duration::from_secs(3);

/// How long telemetry may take to show the vehicle armed after the arm's ACK, as the old GCS
/// waited.
const ARM_CONFIRM: Duration = Duration::from_secs(3);

/// One step of a resume, in the order they go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResumeStage {
    SetCurrent,
    SetMode,
    Arm,
    MissionStart,
}

/// Where a resume stopped. `sent` holds the steps that went through before `step`.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeStopped {
    pub step: ResumeStage,
    pub sent: Vec<ResumeStage>,
    pub fault: ResumeFault,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResumeFault {
    /// The step's command was refused or failed, as an operator command would be.
    Issue(IssueError),
    /// MISSION_SET_CURRENT could not be sent.
    SetCurrent(MissionError),
    /// MISSION_SET_CURRENT went out and MISSION_CURRENT never showed the item.
    SetCurrentUnconfirmed,
    /// The arm was accepted and telemetry never showed the vehicle armed.
    ArmUnconfirmed,
    /// The pilot or a failsafe took the vehicle out of the mission mode before the arm or the
    /// mission start. `mode` is its fresh mode, `None` when not known.
    TakenOver { mode: Option<Mode> },
}

impl From<IssueError> for ResumeFault {
    fn from(error: IssueError) -> Self {
        Self::Issue(error)
    }
}

impl From<RejectReason> for ResumeFault {
    fn from(reason: RejectReason) -> Self {
        Self::Issue(IssueError::Rejected(reason))
    }
}

/// A resume under way: the operator input count it started at and the steps that went through.
struct Resume<'a> {
    commander: &'a Commander,
    sysid: Sysid,
    after: Generation,
    sent: Vec<ResumeStage>,
}

pub(crate) async fn run(
    commander: &Commander,
    transfer: &dyn MissionTransfer,
    sysid: Sysid,
    item: ItemNo,
) -> Result<Vec<ResumeStage>, ResumeStopped> {
    let after = begin(commander, sysid).map_err(|fault| ResumeStopped {
        step: ResumeStage::SetCurrent,
        sent: Vec::new(),
        fault,
    })?;
    let mut resume = Resume {
        commander,
        sysid,
        after,
        sent: Vec::new(),
    };
    resume
        .set_current(transfer, item)
        .await
        .map_err(|fault| resume.stop(ResumeStage::SetCurrent, fault))?;
    resume.sent.push(ResumeStage::SetCurrent);
    if resume.fresh_mode().and_then(Mode::category) != Some(ModeCategory::AutoMission) {
        resume
            .issue(mission_mode(), false)
            .await
            .map_err(|fault| resume.stop(ResumeStage::SetMode, fault))?;
        resume.sent.push(ResumeStage::SetMode);
        // The HEARTBEAT that shows the new mode may come up to a period after the ACK. The arm
        // judges what shows then, so a vehicle that never shows it stops there.
        resume.until(CONFIRM_WINDOW, in_mission).await;
    }
    resume
        .issue(Command::Arm, true)
        .await
        .map_err(|fault| resume.stop(ResumeStage::Arm, fault))?;
    let armed = resume
        .until(ARM_CONFIRM, |vehicle, now| {
            fresh_value(&vehicle.armed, now) == Some(&(Armed::Armed, ArmedBasis::Telemetry))
        })
        .await;
    if !armed {
        return Err(resume.stop(ResumeStage::Arm, ResumeFault::ArmUnconfirmed));
    }
    resume.sent.push(ResumeStage::Arm);
    resume
        .issue(Command::MissionStart { first_item: item }, true)
        .await
        .map_err(|fault| resume.stop(ResumeStage::MissionStart, fault))?;
    resume.sent.push(ResumeStage::MissionStart);
    Ok(resume.sent)
}

/// The vehicle as the resume starts: PX4, seen disarmed, in no pad order. The resume request is
/// operator input, so it moves the input count and ends a land_here wait.
fn begin(commander: &Commander, sysid: Sysid) -> Result<Generation, ResumeFault> {
    let vehicle = commander
        .fleet()
        .snapshot(sysid)
        .ok_or(IssueError::UnknownVehicle)?;
    landed_px4(&vehicle, now().mono)?;
    commander.pad_orders().resume_gate(sysid)?;
    Ok(commander.land_here().cancel(commander.fleet(), sysid))
}

/// A PX4 vehicle whose observations are trusted and that was seen disarmed just now.
fn landed_px4(vehicle: &VehicleSnapshot, now: Instant) -> Result<(), RejectReason> {
    if !vehicle.identity.observations_trusted() {
        return Err(RejectReason::IdentityUnverified);
    }
    if validate::firmware(vehicle.profile)? != Firmware::Px4 {
        return Err(RejectReason::FirmwareUnsupported);
    }
    match vehicle.armed.as_of(now) {
        Freshness::Fresh {
            value: (Armed::Disarmed, _),
            ..
        } => Ok(()),
        Freshness::Fresh { .. } => Err(RejectReason::AlreadyArmed),
        Freshness::Stale { .. } => Err(RejectReason::Stale(FieldGroup::Armed)),
        Freshness::Unknown => Err(RejectReason::Unknown(FieldGroup::Armed)),
    }
}

fn in_mission(vehicle: &VehicleSnapshot, now: Instant) -> bool {
    fresh_value(&vehicle.mode, now).and_then(|mode| mode.category())
        == Some(ModeCategory::AutoMission)
}

fn mission_mode() -> Command {
    Command::SetMode {
        mode: ModeName::new("MISSION").expect("not empty"),
    }
}

impl Resume<'_> {
    fn stop(&self, step: ResumeStage, fault: ResumeFault) -> ResumeStopped {
        ResumeStopped {
            step,
            sent: self.sent.clone(),
            fault,
        }
    }

    fn snapshot(&self) -> Option<std::sync::Arc<VehicleSnapshot>> {
        self.commander.fleet().snapshot(self.sysid)
    }

    fn fresh_mode(&self) -> Option<Mode> {
        let vehicle = self.snapshot()?;
        if !vehicle.identity.observations_trusted() {
            return None;
        }
        fresh_value(&vehicle.mode, now().mono).copied()
    }

    /// Moves the current item in the vehicle's turn, with the vehicle checked again there, and
    /// waits for MISSION_CURRENT to show it.
    async fn set_current(
        &self,
        transfer: &dyn MissionTransfer,
        item: ItemNo,
    ) -> Result<(), ResumeFault> {
        {
            let _turn = self.commander.lane(self.sysid).enter(false).await?;
            let vehicle = self.snapshot().ok_or(IssueError::UnknownVehicle)?;
            landed_px4(&vehicle, now().mono)?;
            if self.commander.land_here().generation(self.sysid) != self.after {
                return Err(IssueError::Overtaken.into());
            }
            transfer
                .set_mission_current(self.sysid, item.0)
                .await
                .map_err(ResumeFault::SetCurrent)?;
        }
        let shown = self
            .until(SET_CURRENT_CONFIRM, |vehicle, now| {
                fresh_value(&vehicle.mission, now).is_some_and(|mission| mission.seq == item.0)
            })
            .await;
        if shown {
            Ok(())
        } else {
            Err(ResumeFault::SetCurrentUnconfirmed)
        }
    }

    /// One step through the commander as the resume's own command. `in_mission` for a step that
    /// goes only to a vehicle seen in the mission mode.
    async fn issue(&self, command: Command, in_mission: bool) -> Result<(), ResumeFault> {
        let kind = InternalKind::Resume {
            after: self.after,
            in_mission,
        };
        match self
            .commander
            .issue(self.sysid, command, CommandSource::Internal(Internal(kind)))
            .await
        {
            Ok(_) => Ok(()),
            Err(IssueError::SequencerReleased) => Err(ResumeFault::TakenOver {
                mode: self.fresh_mode(),
            }),
            Err(error) => Err(ResumeFault::Issue(error)),
        }
    }

    async fn until(
        &self,
        window: Duration,
        seen: impl Fn(&VehicleSnapshot, Instant) -> bool,
    ) -> bool {
        until(self.commander.fleet(), self.sysid, window, seen).await
    }
}

/// Waits up to `window` for the trusted snapshot of `sysid` to show `seen`. False when it did not.
pub(crate) async fn until(
    fleet: &Fleet,
    sysid: Sysid,
    window: Duration,
    seen: impl Fn(&VehicleSnapshot, Instant) -> bool,
) -> bool {
    let mut fleet = fleet.subscribe();
    let give_up = tokio::time::Instant::now() + window;
    loop {
        let shown = fleet
            .borrow_and_update()
            .get(&sysid)
            .is_some_and(|vehicle| {
                vehicle.identity.observations_trusted() && seen(vehicle, now().mono)
            });
        if shown {
            return true;
        }
        tokio::select! {
            changed = fleet.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
            () = tokio::time::sleep_until(give_up) => return false,
        }
    }
}
