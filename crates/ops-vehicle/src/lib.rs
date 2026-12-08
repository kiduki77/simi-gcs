//! Vehicle actors: every vehicle's telemetry merged from all its sources into one snapshot that
//! says how fresh each value is (spec OPS-03).

mod actor;
pub mod decode;
mod fleet;
pub mod fresh;
pub mod http;
pub mod status;

pub use actor::{Delivery, VehicleEvent, VehicleEventKind, VehicleEvents};
pub use decode::{DecodedTelemetry, SourceTag, Tagged, companion_mode, decode};
pub use fleet::{CompanionQueueFull, Fleet, LinkView, LinkViews, telemetry_counts};
pub use status::derive_status;
