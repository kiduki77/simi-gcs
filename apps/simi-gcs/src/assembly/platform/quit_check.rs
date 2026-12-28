//! `GET /api/platform/v1/quit-check` (G8-05, spec PLT-42, appendix B `ShellQuit`): the desktop
//! shell asks whether it may close without asking the operator.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::StatusCode;
use ops_api::{ArmedGuard, GuardDecision, GuardScope, GuardSite};
use ops_link::VehicleNamer;
use serde::Serialize;
use simi_http::{ApiError, AssistantClass, Audit, Auth, DomainError, RouteSpec, Routes};
use utoipa::ToSchema;

use super::health::{HoldBlocker, HoldReason};
use super::listener::LinksHeard;

#[cfg(test)]
mod tests;

/// What the check reads: the guard, whether the links have settled, and the registry names.
pub struct QuitCheckParts {
    pub guard: ArmedGuard,
    pub links: LinksHeard,
    pub name_of: VehicleNamer,
}

#[derive(Clone)]
pub struct QuitChecker {
    parts: Arc<QuitCheckParts>,
}

impl QuitChecker {
    pub fn new(parts: QuitCheckParts) -> QuitChecker {
        QuitChecker {
            parts: Arc::new(parts),
        }
    }

    /// `clear` only when the guard is clear and the links have settled, so an empty fleet right
    /// after boot, or one a stopped link manager no longer fills, never passes.
    fn check(&self) -> QuitCheck {
        let QuitCheckParts {
            guard,
            links,
            name_of,
        } = self.parts.as_ref();
        let blockers = match guard.check(GuardSite::ShellQuit, &GuardScope::AllVehicles) {
            GuardDecision::Clear => Vec::new(),
            GuardDecision::Blocked(blockers) => blockers,
        };
        let links_settling = !links.settled();
        if blockers.is_empty() && !links_settling {
            return QuitCheck::Clear;
        }
        QuitCheck::Confirm {
            blockers: blockers
                .iter()
                .map(|blocker| QuitBlocker {
                    sysid: blocker.sysid.get(),
                    name: name_of(blocker.sysid),
                    reason: HoldBlocker::from(blocker).reason,
                })
                .collect(),
            links_settling,
        }
    }
}

/// The verdict. `confirm` always names a blocker or says the links are settling.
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

/// The peer is not on this PC.
pub(crate) struct LocalOnly;

impl DomainError for LocalOnly {
    fn code(&self) -> &'static str {
        "quit_check_local_only"
    }

    fn status(&self) -> StatusCode {
        StatusCode::FORBIDDEN
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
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

/// Whether the desktop shell may quit without asking the operator. Loopback peers only.
#[utoipa::path(
    get,
    path = "/quit-check",
    responses(
        (status = 200, body = QuitCheck),
        (status = 403, description = "`quit_check_local_only`"),
    ),
)]
async fn get_quit_check(
    State(checker): State<QuitChecker>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<QuitCheck>, ApiError> {
    if !peer.ip().to_canonical().is_loopback() {
        return Err(LocalOnly.into());
    }
    Ok(Json(checker.check()))
}
