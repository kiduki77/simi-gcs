//! `GET /api/platform/v1/quit-check` (G8-05, spec PLT-42, appendix B `ShellQuit`): the desktop
//! shell asks whether it may close without asking the operator.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Json;
use axum::extract::{ConnectInfo, State};
use ops_api::ArmedGuard;
use ops_link::VehicleNamer;
use serde::Serialize;
use simi_http::{ApiError, AssistantClass, Audit, Auth, RouteSpec, Routes};
use utoipa::ToSchema;

use super::health::HoldReason;
use super::listener::LinksHeard;

#[cfg(test)]
mod tests;

/// What the check reads: the guard, whether the links have settled, and the registry names.
#[expect(dead_code, reason = "G8-05 scaffolding; the handler reads it")]
pub struct QuitCheckParts {
    pub guard: ArmedGuard,
    pub links: LinksHeard,
    pub name_of: VehicleNamer,
}

#[derive(Clone)]
pub struct QuitChecker {
    #[expect(dead_code, reason = "G8-05 scaffolding; the handler reads it")]
    parts: Arc<QuitCheckParts>,
}

impl QuitChecker {
    pub fn new(parts: QuitCheckParts) -> QuitChecker {
        QuitChecker {
            parts: Arc::new(parts),
        }
    }
}

/// The verdict. `confirm` always names a blocker or says the links are settling.
#[expect(dead_code, reason = "G8-05 scaffolding; the handler builds it")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum QuitCheck {
    Clear,
    Confirm {
        /// In sysid order.
        blockers: Vec<QuitBlocker>,
        links_settling: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct QuitBlocker {
    pub sysid: u8,
    pub name: String,
    pub reason: HoldReason,
}

pub fn routes(checker: QuitChecker) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(get_quit_check),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(checker)
}

/// Whether the shell may quit without asking. Loopback peers only.
#[utoipa::path(
    get,
    path = "/quit-check",
    responses(
        (status = 200, body = QuitCheck),
        (status = 403, description = "`quit_check_local_only`"),
    ),
)]
async fn get_quit_check(
    State(_checker): State<QuitChecker>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
) -> Result<Json<QuitCheck>, ApiError> {
    todo!("G8-05")
}
