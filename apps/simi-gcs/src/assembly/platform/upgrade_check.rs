//! `GET /api/platform/v1/upgrade-check` (G8-06, appendix B `Upgrade`): the upgrader on this PC
//! asks whether it may stop the service.

use std::net::{IpAddr, SocketAddr};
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

/// What the check reads: the guard, whether the links have settled, the registry names, and the
/// address the server booted on.
#[expect(dead_code, reason = "G8-06 implements the handler")]
pub struct UpgradeCheckParts {
    pub guard: ArmedGuard,
    pub links: LinksHeard,
    pub name_of: VehicleNamer,
    /// `listen` from the config the server booted with.
    pub listen: IpAddr,
}

#[derive(Clone)]
pub struct UpgradeChecker {
    #[expect(dead_code, reason = "G8-06 implements the handler")]
    parts: Arc<UpgradeCheckParts>,
}

impl UpgradeChecker {
    pub fn new(parts: UpgradeCheckParts) -> UpgradeChecker {
        UpgradeChecker {
            parts: Arc::new(parts),
        }
    }
}

/// The verdict. `blocked` always names a blocker or says the links are settling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "verdict", rename_all = "snake_case")]
#[expect(dead_code, reason = "G8-06 implements the handler")]
pub enum UpgradeCheck {
    Clear,
    Blocked {
        /// In sysid order.
        blockers: Vec<UpgradeBlocker>,
        links_settling: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct UpgradeBlocker {
    pub sysid: u8,
    pub name: String,
    pub reason: HoldReason,
}

pub fn routes(checker: UpgradeChecker) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(get_upgrade_check),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(checker)
}

/// Whether the upgrader may stop the service. Loopback peers, or the booted listen address
/// when it names one adapter.
#[utoipa::path(
    get,
    path = "/upgrade-check",
    responses(
        (status = 200, body = UpgradeCheck),
        (status = 403, description = "`upgrade_check_local_only`"),
    ),
)]
async fn get_upgrade_check(
    State(_checker): State<UpgradeChecker>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
) -> Result<Json<UpgradeCheck>, ApiError> {
    todo!("G8-06: the upgrade check")
}
