//! Vehicle setup that the GCS does on the admin's behalf: the NTRIP caster test (spec FLT-19),
//! the connection setup wizard (FLT-25), the parameter list with its descriptions and writes
//! (FLT-28 to FLT-30), sensor and RC calibration with autopilot reboot (FLT-31, FLT-32), ESC
//! calibration (FLT-33), the guided vehicle setup wizard and airframe baselines (FLT-34,
//! FLT-35), and the linked design's parameters (FLT-36).

pub mod baseline;
pub mod calibration;
pub mod compare;
pub mod connection_wizard;
pub mod esc;
pub mod ntrip;
pub mod params;
pub mod proposal;
pub mod reboot;
pub mod wizard;

pub use compare::{DesignUnavailable, LinkedDesigns};
pub use wizard::Setup;
