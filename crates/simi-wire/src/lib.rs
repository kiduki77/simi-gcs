//! Wire contract shared with the drone software (`dx-sky_drone`), byte for byte.

pub mod canonical;
mod decimal;
mod digest;
pub mod jcs;
mod strict;
mod writer;

pub use canonical::{CanonicalError, ContentHash, canonical_json, to_canonical};
pub use digest::ParseDigestError;
pub use jcs::{JcsError, PayloadHash, jcs_json, to_jcs};
