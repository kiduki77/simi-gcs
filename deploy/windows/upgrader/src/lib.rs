//! Upgrades the installed Simi GCS from release N to N+1, and back to N when N+1 does not come
//! up (G8-06, appendix B `Upgrade`). The flow is a journalled state machine over a [`Host`]
//! port; the Windows host drives the SCM, `msiexec` and the GCS's own upgrade check.

mod data;
pub mod flow;
pub mod host;
pub mod journal;
mod release;
mod sddl;
#[cfg(windows)]
pub mod windows;
pub mod wire;

pub use flow::{Command, Outcome, OutcomeKind, Step, run};
pub use host::Host;
pub use journal::Phase;
