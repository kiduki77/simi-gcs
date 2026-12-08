//! Wire contract shared with the drone software (`dx-sky_drone`), byte for byte.

pub mod ai;
pub mod beacon;
pub mod canonical;
pub mod collect;
pub mod config_digest;
pub mod contract;
mod decimal;
pub mod detection;
mod digest;
mod file_name;
pub mod geo;
pub mod jcs;
mod pystr;
pub mod release;
pub mod signing;
pub mod sortie;
mod strict;
pub mod strict_text;
mod writer;

pub use canonical::{CanonicalError, ContentHash, canonical_json, to_canonical};
pub use digest::ParseDigestError;
pub use jcs::{JcsError, PayloadHash, jcs_json, to_jcs};
pub use strict_text::StrictJsonError;
