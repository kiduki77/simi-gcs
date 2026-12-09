//! Vehicle setup that the GCS does on the admin's behalf: the NTRIP caster test (spec FLT-19),
//! the connection setup wizard (FLT-25) and the parameter list with its descriptions (FLT-28,
//! FLT-29).

pub mod connection_wizard;
pub mod ntrip;
pub mod params;
