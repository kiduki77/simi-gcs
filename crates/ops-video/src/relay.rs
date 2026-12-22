//! Sim video relay paths (G6-14). When Studio attaches a sim vehicle, MediaMTX pulls the sim
//! PC's `rtsp://<sim_pc>:47102+4n/main.264` onto `vehicle-<sysid>`, so the sim stream shows like
//! a real vehicle's.
//!
//! The wanted table is the only truth. Each supervisor pass reads MediaMTX's config paths and
//! fixes what differs, so a MediaMTX restart, a failed delete and a leftover path all heal the
//! same way. Explicit `vehicle-<sysid>` config paths belong to the relay alone; the regex path
//! from `mediamtx.yml` and every other name are never touched.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ops_api::Sysid;

use crate::api::{ConfigPath, MediaApi, PathList, PullConf, Unreachable};
use crate::streams::{VideoWarning, vehicle_sysid};

#[cfg(test)]
mod tests;

/// The RTSP path the sim camera publishes on its slot port.
const SIM_CAMERA_PATH: &str = "main.264";
/// The sim camera accepts RTSP over TCP.
const RTSP_TRANSPORT: &str = "tcp";
/// The sim default picture, 1280x720. A relayed stream with more pixels warns.
const DEFAULT_PIXELS: u64 = 1280 * 720;
/// Unchanged `inboundBytes` polls before a relayed stream warns. Three, so one late poll never
/// raises a false alarm.
const STALL_POLLS: u32 = 3;

/// The relay paths the GCS wants, applied to MediaMTX's config on each pass. Cheap to clone.
#[derive(Clone)]
pub struct Relay {
    api: MediaApi,
    /// Never held across an `.await`, so `register` never waits on MediaMTX.
    table: Arc<Mutex<Table>>,
    /// Puts each pass and each unregister delete in one line: there is one MediaMTX.
    io: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct Table {
    wanted: BTreeMap<Sysid, Wanted>,
    generations: u64,
}

#[derive(Clone, Copy)]
struct Wanted {
    source: SocketAddr,
    /// New on each registration and each change of source.
    generation: u64,
}

impl Relay {
    pub fn new(api: MediaApi) -> Relay {
        Relay {
            api,
            table: Arc::default(),
            io: Arc::default(),
        }
    }

    /// Wants `vehicle-<sysid>` pulled from `source`. Never waits on MediaMTX.
    pub fn register(&self, sysid: Sysid, source: SocketAddr) {
        let mut table = self.table();
        if table
            .wanted
            .get(&sysid)
            .is_some_and(|wanted| wanted.source == source)
        {
            return;
        }
        table.generations += 1;
        let generation = table.generations;
        table.wanted.insert(sysid, Wanted { source, generation });
    }

    /// Stops wanting the path and deletes it from MediaMTX. A delete that fails is left to the
    /// next pass.
    pub async fn unregister(&self, sysid: Sysid) {
        self.table().wanted.remove(&sysid);
        let _io = self.io.lock().await;
        if self.table().wanted.contains_key(&sysid) {
            return;
        }
        let name = path_name(sysid);
        match self.api.delete_path(&name).await {
            Ok(200..=299 | 404) => {}
            Ok(status) => tracing::warn!(path = name, status, "relay path not deleted"),
            Err(Unreachable) => tracing::warn!(path = name, "relay path not deleted: no answer"),
        }
    }

    /// The wanted paths: sysid to the RTSP URL pulled.
    pub fn desired(&self) -> BTreeMap<Sysid, String> {
        self.table()
            .wanted
            .iter()
            .map(|(&sysid, wanted)| (sysid, source_url(wanted.source)))
            .collect()
    }

    /// The wanted sysids with their registration generation, for [`RelayWatch::warnings`].
    pub fn relayed(&self) -> BTreeMap<Sysid, u64> {
        self.table()
            .wanted
            .iter()
            .map(|(&sysid, wanted)| (sysid, wanted.generation))
            .collect()
    }

    /// One pass: reads MediaMTX's config paths and fixes what differs from the wanted ones, in
    /// the order delete, patch, add. A config list that cannot be read changes nothing. The pass
    /// ends at the first call with no answer and leaves the rest to the next pass; a call that is
    /// answered but refused is logged and the pass goes on.
    pub async fn reconcile(&self) -> Result<(), Unreachable> {
        let _io = self.io.lock().await;
        let listed = self.api.config_paths().await?;
        let wanted = self.desired();
        let present: BTreeMap<Sysid, &ConfigPath> = listed
            .iter()
            .filter_map(|path| Some((vehicle_sysid(&path.name)?, path)))
            .collect();

        for &sysid in present.keys().filter(|sysid| !wanted.contains_key(sysid)) {
            let name = path_name(sysid);
            match self.api.delete_path(&name).await? {
                200..=299 | 404 => {}
                status => tracing::warn!(path = name, status, "stale relay path not deleted"),
            }
        }
        for (&sysid, url) in &wanted {
            let Some(path) = present.get(&sysid) else {
                continue;
            };
            if pulls(path, url) {
                continue;
            }
            let name = path_name(sysid);
            let status = self.api.patch_path(&name, &pull_conf(url)).await?;
            if !(200..=299).contains(&status) {
                tracing::warn!(path = name, status, "relay path not changed");
            }
        }
        for (&sysid, url) in wanted
            .iter()
            .filter(|(sysid, _)| !present.contains_key(sysid))
        {
            let name = path_name(sysid);
            let status = self.api.add_path(&name, &pull_conf(url)).await?;
            if !(200..=299).contains(&status) {
                tracing::warn!(path = name, status, "relay path not added");
            }
        }
        Ok(())
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn path_name(sysid: Sysid) -> String {
    format!("vehicle-{}", sysid.get())
}

/// `rtsp://<sim_pc>:<port>/main.264`. An IPv6 host is bracketed, with its zone as `%25<id>`.
fn source_url(source: SocketAddr) -> String {
    let host = match source {
        SocketAddr::V4(v4) => v4.ip().to_string(),
        SocketAddr::V6(v6) if v6.scope_id() == 0 => format!("[{}]", v6.ip()),
        SocketAddr::V6(v6) => format!("[{}%25{}]", v6.ip(), v6.scope_id()),
    };
    format!("rtsp://{host}:{}/{SIM_CAMERA_PATH}", source.port())
}

fn pull_conf(url: &str) -> PullConf {
    PullConf {
        source: url.to_owned(),
        rtsp_transport: RTSP_TRANSPORT,
        source_on_demand: false,
    }
}

/// Whether a listed config path already pulls `url` the way the relay would set it.
fn pulls(path: &ConfigPath, url: &str) -> bool {
    path.source.as_deref() == Some(url)
        && path.rtsp_transport.as_deref() == Some(RTSP_TRANSPORT)
        && path.source_on_demand == Some(false)
}

/// The supervisor's stall history of relayed streams.
#[derive(Debug, Default)]
pub struct RelayWatch {
    seen: BTreeMap<Sysid, Seen>,
}

#[derive(Debug)]
struct Seen {
    generation: u64,
    inbound_bytes: u64,
    /// Polls in a row that saw the same `inbound_bytes`.
    unchanged: u32,
}

impl RelayWatch {
    /// The warnings of each relayed stream after one more poll of `paths`. A stream with none is
    /// left out. A counter that moves either way is progress: a restart or a new source counts
    /// again from zero. History is dropped when the path leaves the list or the relay, or is
    /// registered again.
    pub fn warnings(
        &mut self,
        relayed: &BTreeMap<Sysid, u64>,
        paths: &PathList,
    ) -> BTreeMap<Sysid, Vec<VideoWarning>> {
        let mut seen = BTreeMap::new();
        let mut warnings = BTreeMap::new();
        for item in &paths.items {
            let Some(sysid) = vehicle_sysid(&item.name) else {
                continue;
            };
            let Some(&generation) = relayed.get(&sysid) else {
                continue;
            };
            let mut found = Vec::new();
            let pixels = item
                .video()
                .map(|(_, width, height)| u64::from(width) * u64::from(height));
            if pixels.is_some_and(|pixels| pixels > DEFAULT_PIXELS) {
                found.push(VideoWarning::AboveDefaultSize);
            }
            if let (true, Some(inbound_bytes)) = (item.publishing(), item.inbound_bytes) {
                let unchanged = match self.seen.get(&sysid) {
                    Some(before)
                        if before.generation == generation
                            && before.inbound_bytes == inbound_bytes =>
                    {
                        before.unchanged.saturating_add(1)
                    }
                    _ => 0,
                };
                if unchanged >= STALL_POLLS {
                    found.push(VideoWarning::Stalled);
                }
                seen.insert(
                    sysid,
                    Seen {
                        generation,
                        inbound_bytes,
                        unchanged,
                    },
                );
            }
            if !found.is_empty() {
                warnings.insert(sysid, found);
            }
        }
        self.seen = seen;
        warnings
    }
}
