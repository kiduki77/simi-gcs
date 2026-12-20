//! Spec MIS-26, A-22. The PX4 mission resume (G4-12): a vehicle that landed and disarmed with its
//! mission unfinished flies it again from the item the server judged. The steps go one after the
//! other: the current item (MISSION_SET_CURRENT, confirmed by MISSION_CURRENT), the mission mode
//! when the vehicle is not in it, the arm (confirmed by telemetry) and the mission start. Each
//! goes only while no operator input came since the resume began, and the arm and the mission
//! start only to a vehicle seen in the mission mode. The first step that fails ends the resume;
//! nothing it sent is undone.

use ops_api::MissionError;
use simi_mavlink::Mode;

use crate::command::issue::IssueError;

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
