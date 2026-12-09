//! Vehicle setup that the GCS does on the admin's behalf: the NTRIP caster test (spec FLT-19),
//! the connection setup wizard (FLT-25), the parameter list with its descriptions and writes
//! (FLT-28 to FLT-30), and ESC calibration (FLT-33).

pub mod connection_wizard;
pub mod esc;
pub mod ntrip;
pub mod params;
