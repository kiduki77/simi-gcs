//! The video control plane (spec OPS-21, OPS-22, PLT-14). Video bytes never pass through the GCS:
//! vehicles push to MediaMTX and browsers play from it over WHEP. This crate supervises that
//! MediaMTX as a child process, writes its config, answers its auth hook, and publishes which
//! vehicles have a stream.

pub mod api;
pub mod auth_hook;
pub mod config;
pub mod probe;
pub mod relay;
pub mod streams;
pub mod supervisor;

#[cfg(test)]
mod fake;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::Serialize;
use simi_http::{Actor, AssistantClass, Audit, Auth, Authenticator, Role, RouteSpec, Routes};
use tokio::sync::watch;
use utoipa::ToSchema;

pub use auth_hook::{PairedPublishers, Publisher, video_address_allowed};
pub use config::{GcsSide, MEDIA_AUTH_PATH, MediaPorts};
pub use relay::{Relay, RelayWatch};
pub use streams::{
    NoVideoReason, ServerProblem, ServerState, VideoStream, VideoStreams, VideoWarning,
};
pub use supervisor::{
    Launcher, MediaMtxLauncher, OnRestart, Pin, RunningChild, VideoSettingsSource, VideoSetup,
};

use crate::api::MediaApi;
use crate::auth_hook::{Hook, Tickets};
use crate::probe::Probe;
use crate::supervisor::Supervisor;

/// What the video plane is built from.
pub struct VideoParts {
    pub gcs: GcsSide,
    /// Where the generated `mediamtx.yml` is written.
    pub conf_path: PathBuf,
    pub settings: Arc<dyn VideoSettingsSource>,
    pub launcher: Arc<dyn Launcher>,
    pub publishers: Arc<dyn PairedPublishers>,
    pub authenticator: Arc<dyn Authenticator>,
    pub on_restart: OnRestart,
}

/// The running video plane. Cheap to clone.
#[derive(Clone)]
pub struct Video {
    board: watch::Receiver<VideoStreams>,
    tickets: Tickets,
    hook: Hook,
    probe: Probe,
    relay: Relay,
}

impl Video {
    /// Starts the supervisor, which runs while the tokio runtime does.
    pub fn start(parts: VideoParts) -> Video {
        let api = MediaApi::new(parts.gcs.api_base());
        let secret = api.secret().clone();
        let (board, board_rx) = watch::channel(VideoStreams::unreachable(ServerProblem::Starting));
        let tickets = Tickets::new(parts.authenticator, api.clone());
        let probe = Probe {
            ports: parts.gcs.ports,
            api: api.clone(),
        };
        let relay = Relay::new(api.clone());
        tokio::spawn(
            Supervisor {
                gcs: parts.gcs,
                conf_path: parts.conf_path,
                settings: parts.settings,
                launcher: parts.launcher,
                relay: relay.clone(),
                api,
                board,
                on_restart: parts.on_restart,
            }
            .run(),
        );
        Video {
            board: board_rx,
            hook: Hook {
                api_secret: secret,
                tickets: tickets.clone(),
                publishers: parts.publishers,
            },
            tickets,
            probe,
            relay,
        }
    }

    /// The sim relay paths this video plane's supervisor applies.
    pub fn relay(&self) -> Relay {
        self.relay.clone()
    }

    /// The stream list now, then after each change.
    pub fn subscribe(&self) -> watch::Receiver<VideoStreams> {
        self.board.clone()
    }

    /// For `/api/ops/v1`: a vehicle's video.
    pub fn routes(&self) -> Routes {
        Routes::new()
            .route(
                simi_http::handler!(vehicle_video),
                RouteSpec {
                    auth: Auth::Session(Role::Operator),
                    audit: Audit::NotAudited("read only"),
                    assistant: AssistantClass::Read,
                },
            )
            .with_state(self.clone())
    }

    /// For `/api/ops/v1`: the hook MediaMTX calls, at [`MEDIA_AUTH_PATH`].
    pub fn hook_routes(&self) -> Routes {
        auth_hook::routes(self.hook.clone())
    }

    /// For `/api/platform/v1`: the video server test.
    pub fn platform_routes(&self) -> Routes {
        probe::routes(self.probe.clone())
    }
}

/// What a vehicle's video card shows.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VehicleVideo {
    Live {
        /// Where to play it.
        whep_url: String,
        /// Sent as `Authorization: Bearer` on the WHEP request. It stands for this session and
        /// stops working when the session ends, which also ends the playback.
        read_token: String,
        codec: Option<String>,
        width: Option<u32>,
        height: Option<u32>,
    },
    None {
        reason: NoVideoReason,
    },
}

/// One vehicle's video now. The stream list on the app stream says the same without the token.
#[utoipa::path(
    get,
    path = "/vehicles/{sysid}/video",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 200, body = VehicleVideo))
)]
async fn vehicle_video(
    actor: Actor,
    headers: HeaderMap,
    State(video): State<Video>,
    Path(sysid): Path<u8>,
) -> Json<VehicleVideo> {
    let stream = video.board.borrow().vehicle(sysid).cloned();
    Json(match stream {
        Err(reason) => VehicleVideo::None { reason },
        Ok(stream) => match video.tickets.issue(&actor, &headers) {
            Some(read_token) => VehicleVideo::Live {
                whep_url: stream.whep_url,
                read_token,
                codec: stream.codec,
                width: stream.width,
                height: stream.height,
            },
            // A caller with no session cookie (a service token) cannot read video.
            None => VehicleVideo::None {
                reason: NoVideoReason::ServerUnreachable,
            },
        },
    })
}

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![simi_http::situations_of::<crate::auth_hook::MediaAuthRefused>()]
}
