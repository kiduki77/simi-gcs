//! The GCS's side of trust with drones, byte-compatible with `dx-sky_drone`: its Ed25519 identity,
//! pairing from the operator's code, secrets sealed to one drone, and TLS pinned to the drone's key.

#[cfg(windows)]
mod acl;
mod cert;
pub mod envelope;
pub mod first_contact;
pub mod key;
pub mod pairing;
pub mod pin;

pub use key::{GcsIdentity, IdentityError, KeyOrigin, RecordDomain};
pub use pin::{PinRefusal, PinVerifier};
