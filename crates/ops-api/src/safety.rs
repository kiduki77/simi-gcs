//! The check a mission entry runs before it goes out (spec C-8): the vehicle's safety values are
//! read again and compared with the last verified push. `ops-mission` implements it; the command
//! issuer calls it.

use crate::link::{BoxFuture, ParamName};
use crate::vehicle::Sysid;

/// Whether a recent pass may answer for this check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VerifyReuse {
    /// Read the vehicle now.
    Fresh,
    /// A pad order's resume of an armed vehicle may reuse a pass from the same link epoch and
    /// record within the reuse window.
    RecentPass,
}

/// Why the check refused the command.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UnverifiedCause {
    /// No verified push for this sysid.
    NeverPushed,
    /// The vehicle holds another value than the verified push.
    Differs { name: ParamName },
    /// Another firmware, or another release of it, answers as this sysid.
    BoardChanged,
    /// A value, or the firmware version, could not be read. `name` is `None` when no single
    /// parameter is to blame.
    Unreadable { name: Option<ParamName> },
    /// The whole check ran past its deadline.
    Timeout,
    /// A safety push or preview of the vehicle held its turn past the deadline.
    Busy,
    /// The push judged a battery reserve, and the vehicle's latest battery report carries no
    /// remaining percentage, so the battery failsafe cannot fire (G4-22 Q33).
    BatteryMonitorUnsuitable,
    /// The vehicle's onboard fence or rally list is not what the verified push recorded (G4-37).
    OnboardDiffers { item: OnboardItem },
    /// The onboard fence or rally list could not be downloaded (G4-37).
    OnboardUnreadable { item: OnboardItem },
}

/// What the start check downloads besides parameters (G4-37).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OnboardItem {
    Fence,
    Rally,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnverifiedKind {
    NeverPushed,
    Differs,
    BoardChanged,
    Unreadable,
    Timeout,
    Busy,
    BatteryMonitorUnsuitable,
}

impl UnverifiedCause {
    pub fn kind(&self) -> UnverifiedKind {
        match self {
            Self::NeverPushed => UnverifiedKind::NeverPushed,
            Self::Differs { .. } => UnverifiedKind::Differs,
            Self::BoardChanged => UnverifiedKind::BoardChanged,
            Self::Unreadable { .. } => UnverifiedKind::Unreadable,
            Self::Timeout => UnverifiedKind::Timeout,
            Self::Busy => UnverifiedKind::Busy,
            Self::BatteryMonitorUnsuitable => UnverifiedKind::BatteryMonitorUnsuitable,
            Self::OnboardDiffers { .. } | Self::OnboardUnreadable { .. } => {
                todo!("G4-37: onboard causes map to Differs and Unreadable")
            }
        }
    }
}

impl UnverifiedKind {
    /// Asking again cannot pass without the operator: no push, a changed value, another board, a
    /// battery that reports no remaining percentage.
    pub fn permanent(self) -> bool {
        matches!(
            self,
            Self::NeverPushed | Self::Differs | Self::BoardChanged | Self::BatteryMonitorUnsuitable
        )
    }
}

pub trait SafetyVerify: Send + Sync {
    fn verify(
        &self,
        sysid: Sysid,
        reuse: VerifyReuse,
    ) -> BoxFuture<'_, Result<(), UnverifiedCause>>;
}
