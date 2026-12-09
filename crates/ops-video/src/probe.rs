//! The video server connection test (spec PLT-14). It checks what a vehicle and a browser need:
//! MediaMTX's control API answers, and its WHEP and RTSP ports are open on the address the admin
//! is about to advertise. An open port is all the GCS can see; whether a vehicle reaches it
//! depends on the network in between.

use std::net::{IpAddr, SocketAddr};

use axum::Json;
use axum::extract::State;
use serde::{Deserialize, Serialize};
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use tokio::net::TcpStream;
use utoipa::ToSchema;

use crate::api::{CALL_TIMEOUT, MediaApi};
use crate::auth_hook::video_address_allowed;
use crate::config::{GcsSide, MediaPorts};

/// The address to test, as the video settings would hold it.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VideoTestRequest {
    /// `null` is this PC's loopback.
    #[schema(value_type = Option<String>)]
    pub advertise_address: Option<IpAddr>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VideoTest {
    /// `api`, `whep`, `rtsp`, in that order.
    pub checks: Vec<VideoCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VideoCheck {
    pub target: VideoCheckTarget,
    /// `host:port`.
    pub address: String,
    pub outcome: VideoCheckOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VideoCheckTarget {
    /// The control API on 127.0.0.1.
    Api,
    /// Where browsers play.
    Whep,
    /// Where vehicles push.
    Rtsp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VideoCheckOutcome {
    /// The API answered, or the port took a connection.
    Ok,
    Unreachable,
    /// Not an address the video settings may hold, so nothing was tried.
    AddressNotAllowed,
}

#[derive(Clone)]
pub struct Probe {
    pub ports: MediaPorts,
    pub api: MediaApi,
}

impl Probe {
    pub async fn run(&self, advertise: Option<IpAddr>) -> VideoTest {
        let api = VideoCheck {
            target: VideoCheckTarget::Api,
            address: format!("127.0.0.1:{}", self.ports.api),
            outcome: match self.api.paths().await {
                Ok(_) => VideoCheckOutcome::Ok,
                Err(_) => VideoCheckOutcome::Unreachable,
            },
        };
        let host = GcsSide::media_host(advertise);
        let allowed = video_address_allowed(host);
        let (whep, rtsp) = tokio::join!(
            port_check(VideoCheckTarget::Whep, host, self.ports.webrtc, allowed),
            port_check(VideoCheckTarget::Rtsp, host, self.ports.rtsp, allowed),
        );
        VideoTest {
            checks: vec![api, whep, rtsp],
        }
    }
}

async fn port_check(
    target: VideoCheckTarget,
    host: IpAddr,
    port: u16,
    allowed: bool,
) -> VideoCheck {
    let address = SocketAddr::new(host, port);
    let outcome = if !allowed {
        VideoCheckOutcome::AddressNotAllowed
    } else {
        match tokio::time::timeout(CALL_TIMEOUT, TcpStream::connect(address)).await {
            Ok(Ok(_)) => VideoCheckOutcome::Ok,
            _ => VideoCheckOutcome::Unreachable,
        }
    };
    VideoCheck {
        target,
        address: address.to_string(),
        outcome,
    }
}

/// Tests the video server at the given address. Saving the settings applies them at once, so a
/// passing test matches what the GCS then runs.
#[utoipa::path(
    post,
    path = "/video/test",
    request_body = VideoTestRequest,
    responses((status = 200, body = VideoTest))
)]
async fn video_test(
    State(probe): State<Probe>,
    Json(request): Json<VideoTestRequest>,
) -> Json<VideoTest> {
    Json(probe.run(request.advertise_address).await)
}

/// For `/api/platform/v1`.
pub fn routes(probe: Probe) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(video_test),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("a test changes nothing"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(probe)
}
