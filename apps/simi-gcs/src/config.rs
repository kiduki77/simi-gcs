use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// `var/gcs-config.json`. A missing file or field takes its default, so a
/// developer can run `simi-gcs serve` with no config at all. An unknown
/// field is an error, so a misspelled one does not silently fall back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GcsConfig {
    /// The address the HTTP listener binds. Browsers on other PCs need
    /// `0.0.0.0` here and this PC's name or address in `hostnames`.
    pub listen: IpAddr,
    pub http_port: u16,
    /// The TLS listener for vehicle agents (G5).
    pub transfer_port: u16,
    /// The address the studio-link TLS listener binds. Studio runs on
    /// another PC, so it listens on every interface; it serves only
    /// clients with a certificate, and the browser never uses it.
    pub studio_link_listen: IpAddr,
    /// Studio pairs and attaches sim vehicles here (G5-19, G5-20).
    pub studio_link_port: u16,
    /// The UDP ports MAVLink links may use (G2-09).
    pub mavlink_ports: PortRange,
    /// The UDP port vehicle beacons arrive on (G2-08).
    pub beacon_port: u16,
    /// Beacon discovery (spec A-25, decided 2026-12-08). Off by default: anyone on the LAN can
    /// beacon any sysid. On, the GCS listens on `beacon_port` and opens a link to
    /// [`DISCOVERED_LINK_PORT`] on a host after 3 agreeing beacons.
    pub vehicle_discovery: bool,
    /// `Host` values the server answers besides `localhost`, `127.0.0.1`,
    /// and `[::1]`: this PC's names and LAN addresses. Any other `Host` is
    /// refused, so a page on another site cannot reach the server by
    /// pointing its own name at this PC (DNS rebinding).
    pub hostnames: Vec<String>,
    /// The listener speaks TLS, so the session cookie carries `Secure`.
    /// No TLS listener exists yet; setting this now makes the browser drop
    /// the cookie over plain HTTP.
    pub tls: bool,
    /// The built GCS app (`index.html` and `assets/`). Relative to the root.
    pub web_dir: PathBuf,
    /// The largest model file an admin may upload.
    pub model_upload_max_bytes: u64,
    /// MediaMTX, which the GCS runs as its child (G6-13).
    pub video: VideoConfig,
}

/// Where MediaMTX is and the ports it listens on. Whether it runs and on which address are
/// video settings, applied without a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VideoConfig {
    /// The pinned MediaMTX executable, relative to the root or absolute.
    pub mediamtx: PathBuf,
    /// The control API, on 127.0.0.1.
    pub api_port: u16,
    pub rtsp_port: u16,
    pub webrtc_port: u16,
    pub webrtc_udp_port: u16,
}

impl Default for VideoConfig {
    fn default() -> VideoConfig {
        let ports = ops_video::MediaPorts::default();
        VideoConfig {
            mediamtx: PathBuf::from(if cfg!(windows) {
                "mediamtx/mediamtx.exe"
            } else {
                "mediamtx/mediamtx"
            }),
            api_port: ports.api,
            rtsp_port: ports.rtsp,
            webrtc_port: ports.webrtc,
            webrtc_udp_port: ports.webrtc_udp,
        }
    }
}

impl VideoConfig {
    pub fn ports(&self) -> ops_video::MediaPorts {
        ops_video::MediaPorts {
            api: self.api_port,
            rtsp: self.rtsp_port,
            webrtc: self.webrtc_port,
            webrtc_udp: self.webrtc_udp_port,
        }
    }
}

impl Default for GcsConfig {
    fn default() -> GcsConfig {
        GcsConfig {
            listen: IpAddr::V4(Ipv4Addr::LOCALHOST),
            http_port: 8000,
            transfer_port: 8010,
            studio_link_listen: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            studio_link_port: 8443,
            mavlink_ports: PortRange {
                first: 14600,
                last: 14849,
            },
            beacon_port: 14549,
            vehicle_discovery: false,
            hostnames: Vec::new(),
            tls: false,
            web_dir: PathBuf::from("web/apps/gcs/dist"),
            model_upload_max_bytes: fleet_models::DEFAULT_MAX_UPLOAD_BYTES,
            video: VideoConfig::default(),
        }
    }
}

/// Inclusive. `first <= last` holds for every value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawPortRange")]
pub struct PortRange {
    first: u16,
    last: u16,
}

#[derive(Deserialize)]
struct RawPortRange {
    first: u16,
    last: u16,
}

impl PortRange {
    pub fn single(port: u16) -> PortRange {
        PortRange {
            first: port,
            last: port,
        }
    }

    pub fn contains(self, port: u16) -> bool {
        (self.first..=self.last).contains(&port)
    }

    pub fn first(self) -> u16 {
        self.first
    }

    pub fn last(self) -> u16 {
        self.last
    }
}

impl TryFrom<RawPortRange> for PortRange {
    type Error = String;

    fn try_from(raw: RawPortRange) -> Result<PortRange, String> {
        if raw.first > raw.last {
            return Err(format!("port range {}..{} is empty", raw.first, raw.last));
        }
        Ok(PortRange {
            first: raw.first,
            last: raw.last,
        })
    }
}

/// The port a discovered vehicle takes link traffic on (spec A-25).
pub const DISCOVERED_LINK_PORT: u16 = 14550;

#[derive(Debug)]
pub enum ConfigError {
    Read(PathBuf, io::Error),
    Parse(PathBuf, serde_json::Error),
    Invalid(PathBuf, &'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Read(path, error) => write!(f, "{}: {error}", path.display()),
            ConfigError::Parse(path, error) => write!(f, "{}: {error}", path.display()),
            ConfigError::Invalid(path, why) => write!(f, "{}: {why}", path.display()),
        }
    }
}

impl std::error::Error for ConfigError {}

impl GcsConfig {
    /// The defaults when `path` does not exist.
    pub fn load(path: &Path) -> Result<GcsConfig, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(GcsConfig::default());
            }
            Err(error) => return Err(ConfigError::Read(path.to_owned(), error)),
        };
        let config: GcsConfig = serde_json::from_str(&text)
            .map_err(|error| ConfigError::Parse(path.to_owned(), error))?;
        config
            .check()
            .map_err(|why| ConfigError::Invalid(path.to_owned(), why))?;
        Ok(config)
    }

    /// Spec A-25: the GCS does not start when the beacon port is the discovered link port.
    fn check(&self) -> Result<(), &'static str> {
        if self.beacon_port == DISCOVERED_LINK_PORT {
            return Err("beacon_port must differ from the discovered link port 14550");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_take_defaults_and_unknown_fields_are_refused() {
        let config: GcsConfig =
            serde_json::from_str(r#"{"hostnames": ["gcs-pc"], "tls": true}"#).unwrap();
        assert_eq!(config.http_port, 8000);
        assert_eq!(config.hostnames, ["gcs-pc"]);
        assert!(config.tls);
        assert!(serde_json::from_str::<GcsConfig>(r#"{"http_prot": 9000}"#).is_err());
        assert!(
            serde_json::from_str::<GcsConfig>(r#"{"mavlink_ports": {"first": 2, "last": 1}}"#)
                .is_err()
        );
    }

    #[test]
    fn a25_beacon_port_equal_to_link_port_refuses_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gcs-config.json");
        std::fs::write(&path, r#"{"beacon_port": 14550}"#).unwrap();
        assert!(matches!(
            GcsConfig::load(&path),
            Err(ConfigError::Invalid(_, _))
        ));
        std::fs::write(&path, r#"{"beacon_port": 14551}"#).unwrap();
        assert_eq!(GcsConfig::load(&path).unwrap().beacon_port, 14551);
    }
}
