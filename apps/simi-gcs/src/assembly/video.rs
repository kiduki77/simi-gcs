//! The video plane's ports: the video settings, the paired companions that may publish, and the
//! event log for MediaMTX restarts.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use accounts::Accounts;
use fleet_registry::Registry;
use ops_api::{Stamp, Sysid};
use ops_records::{EventKind, GcsEvent, RecordOrigin, Recorder};
use ops_video::{
    GcsSide, MediaMtxLauncher, PairedPublishers, Pin, Publisher, Relay, Video, VideoParts,
    VideoSettingsSource, VideoSetup,
};
use simi_http::{ApiError, BoxFuture};

use crate::assembly::platform::settings::{SectionSettings, Settings, SettingsSection};
use crate::assembly::sim_host::RelayPathPort;
use crate::config::GcsConfig;

/// The MediaMTX build the installer ships, by platform.
pub const PIN: &str = include_str!("../../../../deploy/windows/mediamtx.version");

/// Starts the video plane. MediaMTX runs only while the video settings turn it on.
pub fn start(
    root: &Path,
    config: &GcsConfig,
    settings: Settings,
    registry: Registry,
    accounts: &Accounts,
    recorder: Recorder,
) -> Video {
    Video::start(VideoParts {
        gcs: GcsSide {
            http_port: config.http_port,
            tls: config.tls,
            ports: config.video.ports(),
            log_file: root.join("logs").join("mediamtx.log").display().to_string(),
        },
        conf_path: root.join("var").join("mediamtx.yml"),
        settings: Arc::new(VideoSettings(settings)),
        launcher: Arc::new(MediaMtxLauncher {
            executable: absolute(&root.join(&config.video.mediamtx)),
            pin: Pin::for_this_platform(PIN),
        }),
        publishers: Arc::new(RegistryPublishers(registry)),
        authenticator: Arc::new(accounts.clone()),
        on_restart: Arc::new(move |restarts| {
            recorder.record(GcsEvent {
                at: Stamp::now(),
                sysid: None,
                origin: RecordOrigin::Real,
                kind: EventKind::VideoServerRestarted { restarts },
            });
        }),
    })
}

/// A relative root resolves against the working directory here, once. The launcher refuses a
/// path that is not absolute.
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}

struct VideoSettings(Settings);

impl VideoSettingsSource for VideoSettings {
    fn video(&self) -> BoxFuture<'_, Option<VideoSetup>> {
        Box::pin(async move {
            match self.0.read(SettingsSection::Video).await {
                Ok(view) => match view.settings {
                    SectionSettings::Video(video) => Some(VideoSetup {
                        enabled: video.enabled,
                        advertise: video.advertise_address,
                    }),
                    _ => unreachable!("the video section reads as video settings"),
                },
                Err(error) => {
                    tracing::warn!(?error, "video settings unreadable; MediaMTX left as it is");
                    None
                }
            }
        })
    }
}

/// A vehicle with a paired companion takes video only from that companion's address.
struct RegistryPublishers(Registry);

impl PairedPublishers for RegistryPublishers {
    fn publisher(&self, sysid: Sysid) -> Publisher {
        match self.0.paired_device(sysid) {
            None => Publisher::NoCompanion,
            Some(device) => match device.address.parse::<SocketAddr>() {
                Ok(address) => Publisher::Companion(address.ip()),
                Err(_) => Publisher::Unknown,
            },
        }
    }
}

/// A sim attachment's relay path. Registering never fails: video never breaks an attach.
impl RelayPathPort for Relay {
    fn register(&self, sysid: Sysid, rtsp: SocketAddr) -> BoxFuture<'_, Result<(), ApiError>> {
        Relay::register(self, sysid, rtsp);
        Box::pin(std::future::ready(Ok(())))
    }

    fn unregister(&self, sysid: Sysid) -> BoxFuture<'_, ()> {
        Box::pin(Relay::unregister(self, sysid))
    }
}
