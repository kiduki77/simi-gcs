//! Auto retrieval after landing (spec REC-19): when a vehicle this GCS watched fly lands, the
//! judgment files of its new sorties are retrieved, and landing jobs an arm, a link loss or a
//! restart stopped are resumed.

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_api::{Armed, ArmedGuard, Sysid, VehicleStates};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use utoipa::ToSchema;

use crate::listing::CompanionSortiesPort;
use crate::retrieval::Retrievals;

/// The file roles a landing job takes. Every other role waits for a person.
pub const JUDGMENT_ROLES: &[&str] = &[
    "events",
    "channel",
    "channel_index",
    "photo_metrics",
    "thumbnail",
    "detections",
];

/// What the watcher hears from the vehicle actor's broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmedSignal {
    Changed {
        sysid: Sysid,
        armed: Armed,
    },
    /// The receiver lagged by this many events.
    Missed(u64),
}

/// Why the last landing's sortie was not taken, for the vehicle sortie list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LandingRetrieval {
    Closing,
    LateCompanionUnreachable,
    LateListingUnreadable,
    LateSortieNotOffered,
    StorageInsufficient,
    Undetermined,
}

pub type LandingBook = BTreeMap<Sysid, LandingRetrieval>;

/// What [`AutoRetrieval::spawn`] needs.
pub struct AutoParts {
    pub retrievals: Retrievals,
    pub vehicles: Arc<dyn VehicleStates>,
    pub guard: ArmedGuard,
    pub listings: Arc<dyn CompanionSortiesPort>,
    pub signals: mpsc::Receiver<ArmedSignal>,
}

/// The running watcher.
pub struct AutoRetrieval {
    landing: watch::Receiver<LandingBook>,
}

impl AutoRetrieval {
    pub fn spawn(_parts: AutoParts) -> Self {
        todo!("G6-03 auto watcher")
    }

    pub fn landing(&self) -> watch::Receiver<LandingBook> {
        self.landing.clone()
    }

    /// Stops the watcher, including a start it is in the middle of.
    pub async fn stop(&self) {
        todo!("G6-03 auto watcher stop")
    }
}
