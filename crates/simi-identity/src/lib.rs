//! The GCS's side of trust with drones, byte-compatible with `dx-sky_drone`: its Ed25519 identity,
//! pairing from the operator's code, and secrets sealed to one drone.

#[cfg(windows)]
mod acl;
pub mod envelope;
pub mod key;
pub mod pairing;

pub use key::{GcsIdentity, IdentityError, KeyOrigin};
