//! Keeps MediaMTX running as a child of this GCS, in the shape the video settings ask for.
//!
//! Every [`POLL_EVERY`] the supervisor reads the settings. Video off stops the child. On, it
//! writes the config and starts MediaMTX through `cli-sandbox`, so on Windows the child lives in
//! a Job Object and dies with the GCS. A settings change that changes the config restarts it. A
//! child that ends on its own is started again, after a pause that doubles while it keeps
//! failing fast, and each such restart is reported with the running count. Then it reads the
//! control API and publishes the stream list when it changed.
//!
//! Settings that cannot be read keep what runs; they never turn video on or off.

use std::ffi::OsString;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cli_sandbox::{AllowedCommand, Allowlist, Arg, Limits, Sandboxed};
use sha2::{Digest as _, Sha256};
use simi_http::BoxFuture;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior};

use crate::api::MediaApi;
use crate::config::{GcsSide, MediaMtxConf};
use crate::streams::{ServerProblem, VideoStreams, WhepBase};

pub const POLL_EVERY: Duration = Duration::from_secs(2);
/// A child that ran this long before it ended is not failing fast.
pub const STABLE_AFTER: Duration = Duration::from_secs(30);
pub const MAX_PAUSE: Duration = Duration::from_secs(60);
/// MediaMTX relays a handful of streams; past this it is leaking.
pub const MEMORY_LIMIT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The video settings as the supervisor reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSetup {
    pub enabled: bool,
    /// Where vehicles push and browsers play. `None` is this PC's loopback.
    pub advertise: Option<IpAddr>,
}

/// The settings document, read whenever the supervisor looks.
pub trait VideoSettingsSource: Send + Sync + 'static {
    /// `None` when the settings cannot be read now.
    fn video(&self) -> BoxFuture<'_, Option<VideoSetup>>;
}

/// Starts MediaMTX with the config file at `conf`.
pub trait Launcher: Send + Sync + 'static {
    fn launch<'a>(
        &'a self,
        conf: &'a Path,
    ) -> BoxFuture<'a, Result<Box<dyn RunningChild>, ServerProblem>>;
}

/// A started MediaMTX. Dropping it kills the process.
pub trait RunningChild: Send {
    /// Resolves when the process has ended. Cancel safe: the supervisor drops it on every tick.
    fn exited(&mut self) -> BoxFuture<'_, ()>;
    /// Ends the process and waits until it is gone.
    fn stop(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// The MediaMTX version this GCS ships, from `deploy/windows/mediamtx.version`: a `version` line
/// and one `<platform> <sha256>` line per platform the installer builds for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub version: String,
    pub sha256: [u8; 32],
}

impl Pin {
    /// The pin for the platform this GCS runs on. `None` when the file names none, and then no
    /// MediaMTX starts.
    pub fn for_this_platform(text: &str) -> Option<Pin> {
        let platform = if cfg!(all(windows, target_arch = "x86_64")) {
            "windows-amd64"
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            "linux-amd64"
        } else {
            return None;
        };
        Pin::parse(text, platform)
    }

    pub fn parse(text: &str, platform: &str) -> Option<Pin> {
        let mut version = None;
        let mut sha256 = None;
        for line in text.lines().map(str::trim) {
            match line.split_whitespace().collect::<Vec<_>>()[..] {
                ["version", value] => version = Some(value.to_owned()),
                [name, hex_digest] if name == platform => {
                    let mut digest = [0; 32];
                    hex::decode_to_slice(hex_digest, &mut digest).ok()?;
                    sha256 = Some(digest);
                }
                _ => {}
            }
        }
        Some(Pin {
            version: version?,
            sha256: sha256?,
        })
    }
}

/// Starts the pinned MediaMTX executable, and only that, through the allowlist.
pub struct MediaMtxLauncher {
    pub executable: PathBuf,
    /// `None` when this platform has no pin: nothing starts.
    pub pin: Option<Pin>,
}

const MEDIAMTX: &str = "mediamtx";

impl Launcher for MediaMtxLauncher {
    fn launch<'a>(
        &'a self,
        conf: &'a Path,
    ) -> BoxFuture<'a, Result<Box<dyn RunningChild>, ServerProblem>> {
        Box::pin(async move {
            let pin = self.pin.as_ref().ok_or(ServerProblem::ExecutableMismatch)?;
            let bytes = match tokio::fs::read(&self.executable).await {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(ServerProblem::ExecutableMissing);
                }
                Err(_) => return Err(ServerProblem::StartFailed),
            };
            if Sha256::digest(&bytes)[..] != pin.sha256[..] {
                tracing::error!(executable = %self.executable.display(), version = pin.version, "MediaMTX is not the pinned build");
                return Err(ServerProblem::ExecutableMismatch);
            }
            let allowlist = Allowlist::new(vec![AllowedCommand {
                name: MEDIAMTX,
                executable: self.executable.clone(),
                args: vec![Arg::ExistingFile],
            }]);
            let limits = Limits {
                memory_bytes: Some(MEMORY_LIMIT_BYTES),
                wall_time: None,
            };
            match allowlist.spawn(MEDIAMTX, &[OsString::from(conf)], limits) {
                Ok(child) => Ok(Box::new(SandboxedChild(child)) as Box<dyn RunningChild>),
                Err(error) => {
                    tracing::error!(%error, "MediaMTX did not start");
                    Err(ServerProblem::StartFailed)
                }
            }
        })
    }
}

struct SandboxedChild(Sandboxed);

impl RunningChild for SandboxedChild {
    fn exited(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            match self.0.wait().await {
                Ok(exit) => tracing::warn!(?exit, "MediaMTX ended"),
                Err(error) => tracing::warn!(%error, "MediaMTX ended, status unknown"),
            }
        })
    }

    fn stop(mut self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let _ = self.0.kill().await;
        })
    }
}

/// Called with the number of restarts since the GCS started, after each one.
pub type OnRestart = Arc<dyn Fn(u32) + Send + Sync>;

pub struct Supervisor {
    pub gcs: GcsSide,
    pub conf_path: PathBuf,
    pub settings: Arc<dyn VideoSettingsSource>,
    pub launcher: Arc<dyn Launcher>,
    pub api: MediaApi,
    pub board: watch::Sender<VideoStreams>,
    pub on_restart: OnRestart,
}

struct Running {
    conf: MediaMtxConf,
    whep: WhepBase,
    child: Box<dyn RunningChild>,
    started: Instant,
}

enum Wake {
    Tick,
    Exited,
}

impl Supervisor {
    pub async fn run(self) {
        let mut running: Option<Running> = None;
        let mut restarts = 0_u32;
        let mut fast_failures = 0_u32;
        let mut not_before = Instant::now();
        let mut problem = ServerProblem::Starting;
        let mut ticks = tokio::time::interval(POLL_EVERY);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let wake = {
                let exited = async {
                    match running.as_mut() {
                        Some(run) => run.child.exited().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = ticks.tick() => Wake::Tick,
                    () = exited => Wake::Exited,
                }
            };
            if let Wake::Exited = wake {
                let ended = running.take().expect("only a running child exits");
                restarts = restarts.saturating_add(1);
                (self.on_restart)(restarts);
                fast_failures = if ended.started.elapsed() < STABLE_AFTER {
                    fast_failures.saturating_add(1)
                } else {
                    0
                };
                not_before = Instant::now() + pause(fast_failures);
                problem = ServerProblem::Exited;
                self.publish(VideoStreams::unreachable(problem));
                continue;
            }

            let Some(setup) = self.settings.video().await else {
                continue;
            };
            let desired = setup
                .enabled
                .then(|| MediaMtxConf::new(&self.gcs, setup.advertise));
            if running.as_ref().map(|run| &run.conf) != desired.as_ref() {
                if let Some(run) = running.take() {
                    run.child.stop().await;
                }
                problem = ServerProblem::Starting;
                fast_failures = 0;
                not_before = Instant::now();
            }
            let Some(conf) = desired else {
                self.publish(VideoStreams::off());
                continue;
            };
            if running.is_none() && Instant::now() >= not_before {
                match self.start(&conf).await {
                    Ok(child) => {
                        running = Some(Running {
                            whep: WhepBase::new(
                                GcsSide::media_host(setup.advertise),
                                self.gcs.ports.webrtc,
                            ),
                            conf,
                            child,
                            started: Instant::now(),
                        });
                    }
                    Err(failed) => {
                        problem = failed;
                        fast_failures = fast_failures.saturating_add(1);
                        not_before = Instant::now() + pause(fast_failures);
                    }
                }
            }
            let started = running.as_ref().map(|run| (run.whep.clone(), run.started));
            let board = match started {
                None => VideoStreams::unreachable(problem),
                Some((whep, started)) => match self.api.paths().await {
                    Ok(paths) => VideoStreams::ready(&paths, &whep),
                    Err(_) if started.elapsed() < POLL_EVERY * 3 => {
                        VideoStreams::unreachable(ServerProblem::Starting)
                    }
                    Err(_) => VideoStreams::unreachable(ServerProblem::ApiUnreachable),
                },
            };
            self.publish(board);
        }
    }

    async fn start(&self, conf: &MediaMtxConf) -> Result<Box<dyn RunningChild>, ServerProblem> {
        if let Err(error) = tokio::fs::write(&self.conf_path, conf.to_file_text()).await {
            tracing::error!(%error, path = %self.conf_path.display(), "MediaMTX config not written");
            return Err(ServerProblem::StartFailed);
        }
        self.launcher.launch(&self.conf_path).await
    }

    fn publish(&self, board: VideoStreams) {
        self.board.send_if_modified(|current| {
            let changed = *current != board;
            if changed {
                *current = board;
            }
            changed
        });
    }
}

/// `POLL_EVERY` doubled per fast failure, at most `MAX_PAUSE`.
fn pause(fast_failures: u32) -> Duration {
    let doubled = POLL_EVERY.saturating_mul(1 << fast_failures.min(6));
    doubled.min(MAX_PAUSE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pin_names_one_platform_and_a_full_digest() {
        let text = "# MediaMTX\nversion 1.22.1\nwindows-amd64 ".to_owned()
            + &"ab".repeat(32)
            + "\nlinux-amd64 "
            + &"cd".repeat(32)
            + "\n";
        let windows = Pin::parse(&text, "windows-amd64").unwrap();
        assert_eq!(windows.version, "1.22.1");
        assert_eq!(windows.sha256, [0xab; 32]);
        assert_eq!(Pin::parse(&text, "linux-amd64").unwrap().sha256, [0xcd; 32]);
        assert_eq!(Pin::parse(&text, "darwin-arm64"), None);
        assert_eq!(
            Pin::parse("version 1\nlinux-amd64 abcd\n", "linux-amd64"),
            None
        );
    }

    #[test]
    fn the_shipped_pin_parses_for_every_installer_platform() {
        let text = include_str!("../../../deploy/windows/mediamtx.version");
        for platform in ["windows-amd64", "linux-amd64"] {
            assert!(Pin::parse(text, platform).is_some(), "{platform}");
        }
    }

    #[tokio::test]
    async fn an_executable_that_is_not_the_pinned_build_never_starts() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("mediamtx.exe");
        std::fs::write(&executable, b"not mediamtx").unwrap();
        let conf = dir.path().join("mediamtx.yml");
        std::fs::write(&conf, "{}").unwrap();
        let launcher = MediaMtxLauncher {
            executable: executable.clone(),
            pin: Some(Pin {
                version: "1.22.1".to_owned(),
                sha256: [0; 32],
            }),
        };
        assert_eq!(
            launcher.launch(&conf).await.err(),
            Some(ServerProblem::ExecutableMismatch)
        );
        let unpinned = MediaMtxLauncher {
            executable,
            pin: None,
        };
        assert_eq!(
            unpinned.launch(&conf).await.err(),
            Some(ServerProblem::ExecutableMismatch)
        );
        let missing = MediaMtxLauncher {
            executable: dir.path().join("absent.exe"),
            pin: Some(Pin {
                version: "1.22.1".to_owned(),
                sha256: [0; 32],
            }),
        };
        assert_eq!(
            missing.launch(&conf).await.err(),
            Some(ServerProblem::ExecutableMissing)
        );
    }

    #[test]
    fn the_pause_doubles_and_stops_at_a_minute() {
        assert_eq!(pause(0), POLL_EVERY);
        assert_eq!(pause(1), POLL_EVERY * 2);
        assert_eq!(pause(5), MAX_PAUSE);
        assert_eq!(pause(40), MAX_PAUSE);
    }

    mod running {
        use std::sync::Mutex;

        use super::*;
        use crate::config::MediaPorts;
        use crate::fake::{FakeLauncher, FakeMediaMtx, FakeSessions, FakeSettings};
        use crate::streams::ServerState;
        use crate::{Publisher, Video, VideoParts};

        struct NoCompanions;

        impl crate::PairedPublishers for NoCompanions {
            fn publisher(&self, _: ops_api::Sysid) -> Publisher {
                Publisher::NoCompanion
            }
        }

        struct Harness {
            video: Video,
            settings: FakeSettings,
            launcher: FakeLauncher,
            mediamtx: FakeMediaMtx,
            restarts: Arc<Mutex<Vec<u32>>>,
            _dir: tempfile::TempDir,
        }

        async fn harness(setup: Option<VideoSetup>) -> Harness {
            let dir = tempfile::tempdir().unwrap();
            let mediamtx = FakeMediaMtx::default();
            let (_, api_port) = mediamtx.serve().await;
            let launcher = FakeLauncher::new(mediamtx.clone());
            let settings = FakeSettings::default();
            settings.set(setup);
            let restarts = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&restarts);
            let video = Video::start(VideoParts {
                gcs: GcsSide {
                    http_port: 8000,
                    tls: false,
                    ports: MediaPorts {
                        api: api_port,
                        ..MediaPorts::default()
                    },
                    log_file: "mediamtx.log".to_owned(),
                },
                conf_path: dir.path().join("mediamtx.yml"),
                settings: Arc::new(settings.clone()),
                launcher: Arc::new(launcher.clone()),
                publishers: Arc::new(NoCompanions),
                authenticator: Arc::new(FakeSessions::default()),
                on_restart: Arc::new(move |count| seen.lock().unwrap().push(count)),
            });
            Harness {
                video,
                settings,
                launcher,
                mediamtx,
                restarts,
                _dir: dir,
            }
        }

        const ON: VideoSetup = VideoSetup {
            enabled: true,
            advertise: None,
        };

        async fn until(
            board: &mut watch::Receiver<VideoStreams>,
            done: impl Fn(&VideoStreams) -> bool,
        ) -> VideoStreams {
            tokio::time::timeout(Duration::from_secs(20), board.wait_for(|b| done(b)))
                .await
                .expect("the board reached the state in time")
                .expect("supervisor runs")
                .clone()
        }

        #[tokio::test]
        async fn a_vehicle_stream_shows_once_mediamtx_runs_and_video_off_stops_it() {
            let h = harness(Some(ON)).await;
            h.mediamtx.set_paths(serde_json::json!({ "items": [
                { "name": "vehicle-3", "available": true, "tracks2": [
                    { "codec": "H264", "codecProps": { "width": 1280, "height": 720 } },
                ]},
            ]}));
            let mut board = h.video.subscribe();
            let ready = until(&mut board, |b| b.server == ServerState::Ready).await;
            assert_eq!(ready.streams.len(), 1);
            assert_eq!(
                ready.streams[0].whep_url,
                "http://127.0.0.1:8889/vehicle-3/whep"
            );
            assert_eq!(h.launcher.launches.lock().unwrap().len(), 1);

            h.settings.set(Some(VideoSetup {
                enabled: false,
                advertise: None,
            }));
            until(&mut board, |b| b.server == ServerState::Off).await;
            assert_eq!(*h.launcher.stops.lock().unwrap(), 1);
            assert!(
                h.restarts.lock().unwrap().is_empty(),
                "a stop is not a restart"
            );
        }

        #[tokio::test]
        async fn a_child_that_dies_is_started_again_and_each_restart_is_counted() {
            let h = harness(Some(ON)).await;
            let mut board = h.video.subscribe();
            until(&mut board, |b| b.server == ServerState::Ready).await;

            h.launcher.kill();
            until(&mut board, |b| b.problem == Some(ServerProblem::Exited)).await;
            assert_eq!(*h.restarts.lock().unwrap(), [1]);
            until(&mut board, |b| b.server == ServerState::Ready).await;
            assert_eq!(h.launcher.launches.lock().unwrap().len(), 2);

            h.launcher.kill();
            until(&mut board, |b| b.problem == Some(ServerProblem::Exited)).await;
            assert_eq!(*h.restarts.lock().unwrap(), [1, 2]);
        }

        #[tokio::test]
        async fn a_new_advertised_address_rewrites_the_config_and_restarts_without_counting() {
            let h = harness(Some(ON)).await;
            let mut board = h.video.subscribe();
            until(&mut board, |b| b.server == ServerState::Ready).await;
            let lan = "192.168.0.10".parse().unwrap();
            h.settings.set(Some(VideoSetup {
                enabled: true,
                advertise: Some(lan),
            }));
            let launches = Arc::clone(&h.launcher.launches);
            tokio::time::timeout(Duration::from_secs(20), async {
                while launches.lock().unwrap().len() < 2 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("restarted with the new config");
            let conf: serde_json::Value =
                serde_json::from_str(&h.launcher.launches.lock().unwrap()[1]).unwrap();
            assert_eq!(
                conf["webrtcAllowOrigins"],
                serde_json::json!(["http://192.168.0.10:8000"])
            );
            assert_eq!(conf["rtspAddress"], "192.168.0.10:8554");
            assert!(h.restarts.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn unreadable_settings_leave_mediamtx_as_it_is() {
            let h = harness(Some(ON)).await;
            let mut board = h.video.subscribe();
            until(&mut board, |b| b.server == ServerState::Ready).await;
            h.settings.set(None);
            tokio::time::sleep(POLL_EVERY * 2).await;
            assert_eq!(board.borrow().server, ServerState::Ready);
            assert_eq!(*h.launcher.stops.lock().unwrap(), 0);
        }
    }
}
