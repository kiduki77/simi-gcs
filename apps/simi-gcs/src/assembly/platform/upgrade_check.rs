//! `GET /api/platform/v1/upgrade-check` (G8-06, appendix B `Upgrade`): the upgrader on this PC
//! asks whether it may stop the service.

use std::net::{IpAddr, SocketAddr};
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

/// The fault seam of the upgrade scenario on Windows: one migration that fails when its table
/// already exists. Only `upgrader.yml` builds it.
#[cfg(feature = "upgrade-probe")]
pub const PROBE_MIGRATIONS: simi_store::MigrationSet = simi_store::MigrationSet::new(
    "upgrade_probe",
    &[simi_store::Migration::new(
        "0001_upgrade_probe",
        "CREATE TABLE upgrade_probe (id INTEGER PRIMARY KEY) STRICT;",
    )],
);

/// What the check reads: the guard, whether the links have settled, the registry names, and the
/// address the server booted on.
pub struct UpgradeCheckParts {
    pub guard: ArmedGuard,
    pub links: LinksHeard,
    pub name_of: VehicleNamer,
    /// `listen` from the config the server booted with.
    pub listen: IpAddr,
}

#[derive(Clone)]
pub struct UpgradeChecker {
    parts: Arc<UpgradeCheckParts>,
}

impl UpgradeChecker {
    pub fn new(parts: UpgradeCheckParts) -> UpgradeChecker {
        UpgradeChecker {
            parts: Arc::new(parts),
        }
    }

    /// Loopback in either form, or the booted listen address when it names one adapter.
    fn is_local(&self, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        let listen = self.parts.listen.to_canonical();
        peer.is_loopback() || (!listen.is_unspecified() && peer == listen)
    }

    fn check(&self) -> UpgradeCheck {
        let links_settling = !self.parts.links.settled();
        let blockers: Vec<UpgradeBlocker> = match self
            .parts
            .guard
            .check(GuardSite::Upgrade, &GuardScope::AllVehicles)
        {
            GuardDecision::Clear => Vec::new(),
            GuardDecision::Blocked(blockers) => blockers
                .iter()
                .map(|blocker| UpgradeBlocker {
                    sysid: blocker.sysid.get(),
                    name: (self.parts.name_of)(blocker.sysid),
                    reason: HoldBlocker::from(blocker).reason,
                })
                .collect(),
        };
        if blockers.is_empty() && !links_settling {
            UpgradeCheck::Clear
        } else {
            UpgradeCheck::Blocked {
                blockers,
                links_settling,
            }
        }
    }
}

/// The verdict. `blocked` always names a blocker or says the links are settling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "verdict", rename_all = "snake_case")]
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

/// The peer is another PC.
pub(crate) struct LocalOnly;

impl DomainError for LocalOnly {
    fn code(&self) -> &'static str {
        "upgrade_check_local_only"
    }

    fn status(&self) -> StatusCode {
        StatusCode::FORBIDDEN
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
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
    State(checker): State<UpgradeChecker>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<UpgradeCheck>, ApiError> {
    if !checker.is_local(peer.ip()) {
        return Err(LocalOnly.into());
    }
    Ok(Json(checker.check()))
}
