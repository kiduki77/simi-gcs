//! Vehicle readiness (spec OPS-12) as data: each check `pass`, `fail` or `unknown` with a reason
//! code, and the vehicle's status. `ops-vehicle` judges it; the fleet view (spec FLT-10) reads it.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::Sysid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnknownCause {
    /// No link reaches the vehicle.
    Unreachable,
    /// The vehicle is reached, but the value is missing, stale, untrusted or could not be read.
    Unreadable,
    /// Nothing to judge against: the setting the check needs does not exist.
    NotConfigured,
}

/// A failed or unknown outcome always says why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    Pass,
    Fail {
        reason: &'static str,
    },
    Unknown {
        cause: UnknownCause,
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Check {
    /// Snake case, unique within one readiness.
    pub id: &'static str,
    pub outcome: Outcome,
    /// What the operator can do next, when there is one thing to do.
    pub hint_code: Option<&'static str>,
}

impl Check {
    pub const fn new(id: &'static str, outcome: Outcome) -> Self {
        Self {
            id,
            outcome,
            hint_code: None,
        }
    }

    pub const fn hint(self, hint_code: &'static str) -> Self {
        Self {
            hint_code: Some(hint_code),
            ..self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReadinessStatus {
    /// Every check passed.
    Ready,
    /// A check failed.
    NotReady,
    /// The vehicle is unreachable, or no check failed but some could not be judged.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub sysid: Sysid,
    pub status: ReadinessStatus,
    pub checks: Vec<Check>,
}

/// Every vehicle's readiness as last judged, by sysid.
pub type ReadinessBook = Arc<BTreeMap<Sysid, Readiness>>;
