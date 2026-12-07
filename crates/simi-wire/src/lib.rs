//! Wire contract shared with the drone software (`dx-sky_drone`), byte for byte.

pub mod ai;
pub mod canonical;
pub mod collect;
mod decimal;
pub mod detection;
mod digest;
mod file_name;
pub mod geo;
pub mod jcs;
pub mod sortie;
mod strict;
mod writer;

pub use canonical::{CanonicalError, ContentHash, canonical_json, to_canonical};
pub use digest::ParseDigestError;
pub use jcs::{JcsError, PayloadHash, jcs_json, to_jcs};
