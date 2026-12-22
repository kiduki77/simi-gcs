//! The stream list (spec OPS-21). The supervisor reads MediaMTX's paths every
//! [`POLL_EVERY`](crate::supervisor::POLL_EVERY) and publishes the list only when it changed, so
//! the app stream sends it once on connect and again on each change. The server decides every
//! WHEP URL; a screen never rewrites one.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

use ops_api::Sysid;
use serde::Serialize;
use utoipa::ToSchema;

use crate::api::PathList;

/// Every vehicle path MediaMTX has, and whether the server can play anything at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VideoStreams {
    pub server: ServerState,
    /// Why the server is not [`ServerState::Ready`], for an admin. `None` when it is, or when
    /// video is off.
    pub problem: Option<ServerProblem>,
    /// By sysid. Empty unless the server is ready.
    pub streams: Vec<VideoStream>,
}

impl VideoStreams {
    pub fn off() -> VideoStreams {
        VideoStreams {
            server: ServerState::Off,
            problem: None,
            streams: Vec::new(),
        }
    }

    pub fn unreachable(problem: ServerProblem) -> VideoStreams {
        VideoStreams {
            server: ServerState::Unreachable,
            problem: Some(problem),
            streams: Vec::new(),
        }
    }

    /// The ready list from MediaMTX's paths. A name that is not `vehicle-<sysid>` is left out.
    /// `warnings` are the relay's, by sysid.
    pub fn ready(
        paths: &PathList,
        whep: &WhepBase,
        warnings: &BTreeMap<Sysid, Vec<VideoWarning>>,
    ) -> VideoStreams {
        let mut streams: Vec<VideoStream> = paths
            .items
            .iter()
            .filter_map(|item| {
                let sysid = vehicle_sysid(&item.name)?;
                let video = item.video();
                Some(VideoStream {
                    sysid: sysid.get(),
                    whep_url: whep.url(sysid),
                    publishing: item.publishing(),
                    codec: video.as_ref().map(|(codec, _, _)| codec.clone()),
                    width: video.as_ref().map(|&(_, width, _)| width),
                    height: video.as_ref().map(|&(_, _, height)| height),
                    warnings: warnings.get(&sysid).cloned().unwrap_or_default(),
                })
            })
            .collect();
        streams.sort_by_key(|stream| stream.sysid);
        streams.dedup_by_key(|stream| stream.sysid);
        VideoStreams {
            server: ServerState::Ready,
            problem: None,
            streams,
        }
    }

    /// What one vehicle's video card shows.
    pub fn vehicle(&self, sysid: u8) -> Result<&VideoStream, NoVideoReason> {
        match self.server {
            ServerState::Off => return Err(NoVideoReason::Off),
            ServerState::Unreachable => return Err(NoVideoReason::ServerUnreachable),
            ServerState::Ready => {}
        }
        let stream = self
            .streams
            .iter()
            .find(|stream| stream.sysid == sysid)
            .ok_or(NoVideoReason::NoStream)?;
        if stream.publishing {
            Ok(stream)
        } else {
            Err(NoVideoReason::NotPublishing)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    /// Video is off in the settings.
    Off,
    /// On, but MediaMTX is starting, failed, or does not answer its control API.
    Unreachable,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServerProblem {
    /// Not started yet, or restarting after a settings change.
    Starting,
    /// No MediaMTX executable where the GCS looks.
    ExecutableMissing,
    /// The executable is not the pinned version.
    ExecutableMismatch,
    /// The executable did not start.
    StartFailed,
    /// It started and then ended; the supervisor starts it again.
    Exited,
    /// It runs but its control API does not answer.
    ApiUnreachable,
}

/// One vehicle path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VideoStream {
    #[schema(minimum = 1, maximum = 250)]
    pub sysid: u8,
    /// Where a browser plays it.
    pub whep_url: String,
    /// A publisher is sending to it now.
    pub publishing: bool,
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Throughput warnings for a relayed sim stream. Always `[]` for a stream a vehicle pushes.
    pub warnings: Vec<VideoWarning>,
}

/// Why a relayed stream needs a look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VideoWarning {
    /// More pixels than the sim default of 1280x720.
    AboveDefaultSize,
    /// Its received bytes have not moved for several polls.
    Stalled,
}

/// Why a vehicle shows no video. The video card names each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoVideoReason {
    Off,
    ServerUnreachable,
    /// MediaMTX has no path for this vehicle.
    NoStream,
    /// The path exists but nothing is publishing to it.
    NotPublishing,
}

/// `vehicle-<sysid>`, sysid 1 to 250 with no leading zero.
pub fn vehicle_sysid(path: &str) -> Option<Sysid> {
    let digits = path.strip_prefix("vehicle-")?;
    if digits.is_empty() || digits.len() > 3 || digits.starts_with('0') {
        return None;
    }
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Sysid::new(digits.parse().ok()?)
}

/// The base every WHEP URL starts with: the advertised host's WebRTC port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhepBase(String);

impl WhepBase {
    pub fn new(host: IpAddr, port: u16) -> WhepBase {
        WhepBase(format!("http://{}", SocketAddr::new(host, port)))
    }

    pub fn url(&self, sysid: Sysid) -> String {
        format!("{}/vehicle-{}/whep", self.0, sysid.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(json: serde_json::Value) -> PathList {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn only_vehicle_paths_become_streams() {
        for (name, sysid) in [
            ("vehicle-1", Some(1)),
            ("vehicle-250", Some(250)),
            ("vehicle-251", None),
            ("vehicle-0", None),
            ("vehicle-01", None),
            ("vehicle-", None),
            ("vehicle-1a", None),
            ("camera-1", None),
        ] {
            assert_eq!(vehicle_sysid(name).map(Sysid::get), sysid, "{name}");
        }
    }

    #[test]
    fn the_list_carries_codec_size_and_a_whep_url_the_server_chose() {
        let list = paths(serde_json::json!({ "items": [
            { "name": "vehicle-3", "available": true, "tracks2": [
                { "codec": "Opus", "codecProps": { "channelCount": 2 } },
                { "codec": "H264", "codecProps": { "width": 1280, "height": 720 } },
            ]},
            { "name": "vehicle-2", "ready": false },
            { "name": "other" },
        ]}));
        let whep = WhepBase::new("192.168.0.10".parse().unwrap(), 8889);
        let streams = VideoStreams::ready(&list, &whep, &BTreeMap::new());
        assert_eq!(
            streams.streams,
            [
                VideoStream {
                    sysid: 2,
                    whep_url: "http://192.168.0.10:8889/vehicle-2/whep".to_owned(),
                    publishing: false,
                    codec: None,
                    width: None,
                    height: None,
                    warnings: Vec::new(),
                },
                VideoStream {
                    sysid: 3,
                    whep_url: "http://192.168.0.10:8889/vehicle-3/whep".to_owned(),
                    publishing: true,
                    codec: Some("H264".to_owned()),
                    width: Some(1280),
                    height: Some(720),
                    warnings: Vec::new(),
                },
            ]
        );
        assert!(streams.vehicle(3).is_ok());
        assert_eq!(streams.vehicle(2), Err(NoVideoReason::NotPublishing));
        assert_eq!(streams.vehicle(9), Err(NoVideoReason::NoStream));
        assert_eq!(VideoStreams::off().vehicle(3), Err(NoVideoReason::Off));
        assert_eq!(
            VideoStreams::unreachable(ServerProblem::Exited).vehicle(3),
            Err(NoVideoReason::ServerUnreachable)
        );
    }
}
