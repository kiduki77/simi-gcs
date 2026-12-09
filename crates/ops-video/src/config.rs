//! `mediamtx.yml`, built from Rust types. JSON is YAML, so the file is written as JSON and an
//! unknown or misspelled key is a compile error here instead of a MediaMTX start error.
//!
//! MediaMTX asks [`MEDIA_AUTH_PATH`] on this GCS about every publish, read, and control API call;
//! nothing is left out of the hook. The control API listens on loopback only, and the hook
//! admits a call only with the secret the GCS's own client sends, since any local process or a
//! browser page could reach loopback. RTSP and WebRTC listen on the advertised address only, or
//! on loopback when there is none, and only the GCS's own origin may open a WebRTC session from
//! a browser.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde::Serialize;

/// The hook route, under the operations API. The generated config and the router both use it.
pub const MEDIA_AUTH_ROUTE: &str = "/internal/media-auth";
/// Where the operations API is mounted.
pub const OPS_API: &str = "/api/ops/v1";
/// The full path MediaMTX calls.
pub const MEDIA_AUTH_PATH: &str = "/api/ops/v1/internal/media-auth";

/// The ports MediaMTX listens on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaPorts {
    /// The control API, on 127.0.0.1 only.
    pub api: u16,
    pub rtsp: u16,
    /// WHEP over HTTP.
    pub webrtc: u16,
    /// WebRTC media (ICE over UDP).
    pub webrtc_udp: u16,
}

impl Default for MediaPorts {
    fn default() -> Self {
        MediaPorts {
            api: 9997,
            rtsp: 8554,
            webrtc: 8889,
            webrtc_udp: 8189,
        }
    }
}

/// What the GCS is, as MediaMTX needs to know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcsSide {
    /// The main API port, where the hook is.
    pub http_port: u16,
    /// The main API speaks TLS, so its origin is `https`.
    pub tls: bool,
    pub ports: MediaPorts,
    /// MediaMTX's own log file.
    pub log_file: String,
}

impl GcsSide {
    /// The address vehicles push to and browsers play from: the advertised one, or loopback.
    pub fn media_host(advertise: Option<IpAddr>) -> IpAddr {
        advertise.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
    }

    /// The GCS's origin, as a browser that plays from `advertise` sends it.
    pub fn origin(&self, advertise: Option<IpAddr>) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        let host = SocketAddr::new(Self::media_host(advertise), self.http_port);
        format!("{scheme}://{host}")
    }

    pub fn api_base(&self) -> String {
        format!("http://127.0.0.1:{}", self.ports.api)
    }
}

/// One authHTTPExclude entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Permission {
    pub action: &'static str,
}

/// The keys this GCS sets. Every other key keeps MediaMTX's default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaMtxConf {
    pub log_level: &'static str,
    pub log_destinations: Vec<&'static str>,
    pub log_file: String,

    pub auth_method: &'static str,
    #[serde(rename = "authHTTPAddress")]
    pub auth_http_address: String,
    #[serde(rename = "authHTTPExclude")]
    pub auth_http_exclude: Vec<Permission>,

    pub api: bool,
    pub api_address: String,
    pub metrics: bool,
    pub pprof: bool,
    pub playback: bool,

    pub rtsp: bool,
    pub rtsp_address: String,
    /// TCP only: vehicles push over TCP, and no RTP port range needs to be open.
    pub rtsp_transports: Vec<&'static str>,

    pub webrtc: bool,
    pub webrtc_address: String,
    pub webrtc_allow_origins: Vec<String>,
    #[serde(rename = "webrtcLocalUDPAddress")]
    pub webrtc_local_udp_address: String,
    pub webrtc_additional_hosts: Vec<String>,

    pub rtmp: bool,
    pub hls: bool,
    pub srt: bool,
    pub moq: bool,

    pub paths: Paths,
}

/// Only vehicle paths exist; MediaMTX refuses any other name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Paths {
    #[serde(rename = "~^vehicle-[0-9]+$")]
    pub vehicles: Empty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Empty {}

impl MediaMtxConf {
    pub fn new(gcs: &GcsSide, advertise: Option<IpAddr>) -> MediaMtxConf {
        let host = GcsSide::media_host(advertise);
        let on_host = |port| SocketAddr::new(host, port).to_string();
        MediaMtxConf {
            log_level: "info",
            log_destinations: vec!["file"],
            log_file: gcs.log_file.clone(),
            auth_method: "http",
            auth_http_address: format!("http://127.0.0.1:{}{MEDIA_AUTH_PATH}", gcs.http_port),
            auth_http_exclude: Vec::new(),
            api: true,
            api_address: format!("127.0.0.1:{}", gcs.ports.api),
            metrics: false,
            pprof: false,
            playback: false,
            rtsp: true,
            rtsp_address: on_host(gcs.ports.rtsp),
            rtsp_transports: vec!["tcp"],
            webrtc: true,
            webrtc_address: on_host(gcs.ports.webrtc),
            webrtc_allow_origins: vec![gcs.origin(advertise)],
            webrtc_local_udp_address: on_host(gcs.ports.webrtc_udp),
            webrtc_additional_hosts: advertise
                .filter(|address| !address.is_loopback())
                .map(|address| address.to_string())
                .into_iter()
                .collect(),
            rtmp: false,
            hls: false,
            srt: false,
            moq: false,
            paths: Paths { vehicles: Empty {} },
        }
    }

    pub fn to_file_text(&self) -> String {
        serde_json::to_string_pretty(self).expect("the config serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gcs() -> GcsSide {
        GcsSide {
            http_port: 8000,
            tls: false,
            ports: MediaPorts::default(),
            log_file: "logs/mediamtx.log".to_owned(),
        }
    }

    #[test]
    fn config_origin_not_wildcard() {
        for advertise in [None, Some("192.168.0.10".parse().unwrap())] {
            let conf = MediaMtxConf::new(&gcs(), advertise);
            assert_eq!(conf.webrtc_allow_origins.len(), 1);
            let origin = &conf.webrtc_allow_origins[0];
            assert!(!origin.contains('*'), "{origin}");
            let text = conf.to_file_text();
            let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed["webrtcAllowOrigins"], serde_json::json!([origin]));
        }
        let lan = MediaMtxConf::new(&gcs(), Some("192.168.0.10".parse().unwrap()));
        assert_eq!(lan.webrtc_allow_origins, ["http://192.168.0.10:8000"]);
        let own = MediaMtxConf::new(&gcs(), None);
        assert_eq!(own.webrtc_allow_origins, ["http://127.0.0.1:8000"]);
    }

    #[test]
    fn no_action_skips_the_hook() {
        let conf = MediaMtxConf::new(&gcs(), None);
        let parsed: serde_json::Value = serde_json::from_str(&conf.to_file_text()).unwrap();
        assert_eq!(parsed["authHTTPExclude"], serde_json::json!([]));
        assert_eq!(parsed["authMethod"], "http");
        assert_eq!(parsed["metrics"], false);
        assert_eq!(parsed["pprof"], false);
    }

    #[test]
    fn auth_hook_path_shared_constant() {
        assert_eq!(MEDIA_AUTH_PATH, format!("{OPS_API}{MEDIA_AUTH_ROUTE}"));
        let conf = MediaMtxConf::new(&gcs(), None);
        assert_eq!(
            conf.auth_http_address,
            format!("http://127.0.0.1:8000{OPS_API}{MEDIA_AUTH_ROUTE}")
        );
    }

    #[test]
    fn nothing_listens_beyond_the_advertised_address_and_the_api_stays_on_loopback() {
        let conf = MediaMtxConf::new(&gcs(), None);
        assert_eq!(conf.api_address, "127.0.0.1:9997");
        assert_eq!(conf.rtsp_address, "127.0.0.1:8554");
        assert_eq!(conf.webrtc_address, "127.0.0.1:8889");
        assert_eq!(conf.webrtc_local_udp_address, "127.0.0.1:8189");
        assert!(conf.webrtc_additional_hosts.is_empty());

        let v6 = MediaMtxConf::new(&gcs(), Some("fd00::5".parse().unwrap()));
        assert_eq!(v6.rtsp_address, "[fd00::5]:8554");
        assert_eq!(v6.webrtc_allow_origins, ["http://[fd00::5]:8000"]);
        assert_eq!(v6.webrtc_additional_hosts, ["fd00::5"]);
        assert_eq!(v6.api_address, "127.0.0.1:9997");
    }
}
