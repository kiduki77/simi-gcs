//! Sim video relay paths (G6-14). When Studio attaches a sim vehicle, MediaMTX pulls the sim
//! PC's `rtsp://<sim_pc>:47102+4n/main.264` onto `vehicle-<sysid>`, so the sim stream shows like
//! a real vehicle's.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use ops_api::Sysid;

use crate::api::{MediaApi, PathList, Unreachable};
use crate::streams::VideoWarning;

#[cfg(test)]
mod tests;

/// The relay paths the GCS wants, applied to MediaMTX's config on each pass. Cheap to clone.
#[derive(Clone)]
pub struct Relay {}

impl Relay {
    pub fn new(api: MediaApi) -> Relay {
        drop(api);
        todo!("G6-14")
    }

    /// Wants `vehicle-<sysid>` pulled from `source`. Never waits on MediaMTX.
    pub fn register(&self, sysid: Sysid, source: SocketAddr) {
        todo!("G6-14: register {sysid:?} {source}")
    }

    /// Stops wanting the path and deletes it from MediaMTX.
    pub async fn unregister(&self, sysid: Sysid) {
        todo!("G6-14: unregister {sysid:?}")
    }

    /// The wanted paths: sysid to the RTSP URL pulled.
    pub fn desired(&self) -> BTreeMap<Sysid, String> {
        todo!("G6-14")
    }

    /// The wanted sysids with their registration generation, for [`RelayWatch::warnings`].
    pub fn relayed(&self) -> BTreeMap<Sysid, u64> {
        todo!("G6-14")
    }

    /// One pass: reads MediaMTX's config paths and fixes what differs from the wanted ones.
    pub async fn reconcile(&self) -> Result<(), Unreachable> {
        todo!("G6-14")
    }
}

/// The supervisor's stall history of relayed streams.
#[derive(Debug, Default)]
pub struct RelayWatch {}

impl RelayWatch {
    /// The warnings of each relayed stream after one more poll of `paths`.
    pub fn warnings(
        &mut self,
        relayed: &BTreeMap<Sysid, u64>,
        paths: &PathList,
    ) -> BTreeMap<Sysid, Vec<VideoWarning>> {
        todo!("G6-14: {relayed:?} {}", paths.items.len())
    }
}
