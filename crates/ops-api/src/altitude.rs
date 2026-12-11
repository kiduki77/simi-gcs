//! The flight altitude limit (spec appendix C-9, plan decision 27): metres above the ground no
//! command or mission may exceed without an approval number. Settings own the value; the
//! command issuer reads it through [`AltitudeLimit`].

use std::num::NonZeroU32;

use crate::link::BoxFuture;

/// A limit in whole metres above the ground. Never 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AglLimit(NonZeroU32);

impl AglLimit {
    pub fn new(metres: u32) -> Option<AglLimit> {
        NonZeroU32::new(metres).map(AglLimit)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }
}

/// The saved settings could not be read, so no limit is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitUnreadable;

pub trait AltitudeLimit: Send + Sync {
    fn max_agl(&self) -> BoxFuture<'_, Result<AglLimit, LimitUnreadable>>;
}
