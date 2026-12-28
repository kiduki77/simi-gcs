//! `/api/platform/v1`: the GCS itself, as opposed to a domain.

pub mod audit;
pub mod backup;
pub mod first_run;
pub mod health;
pub mod inbox;
pub mod install_token;
pub mod listener;
pub mod model_files;
pub mod network;
pub mod quit_check;
pub mod removable;
pub mod restore;
pub mod retention;
pub mod settings;
pub mod system_check;
pub mod upgrade_check;
pub mod vworld;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Serialize;
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Role, RouteSpec, Routes,
};
use simi_secrets::Secrets;
use simi_store::Store;
use utoipa::ToSchema;

use install_token::InstallTokenReport;
use network::NetworkAdapter;
use system_check::{SystemCheck, SystemCheckReport, WatchedPort};
use vworld::{Vworld, VworldKeyView, VworldKeyWrite, VworldTest};

/// The host-facing parts of the platform API: system check, adapters, install token, map key.
#[derive(Clone)]
pub struct Host {
    pub system_check: SystemCheck,
    /// `var/install-token`.
    pub install_token: PathBuf,
    pub vworld: Vworld,
}

impl Host {
    /// The host of a GCS whose data lives in `var`, with the process's one [`Secrets`].
    pub fn new(store: Store, var: &Path, ports: Vec<WatchedPort>, secrets: Secrets) -> Host {
        Host {
            system_check: SystemCheck {
                store,
                var: var.to_owned(),
                database: var.join("gcs.db"),
                ports,
                field_analysis: None,
            },
            install_token: var.join("install-token"),
            vworld: Vworld::new(secrets, vworld::VWORLD_BASE),
        }
    }
}

type Shared = Arc<Host>;

pub fn host_routes(host: Host) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let change = |name| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(EventKind::setting(name)),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(get_system_check), read)
        .route(simi_http::handler!(get_network_adapters), read)
        .route(simi_http::handler!(get_install_token), read)
        .route(simi_http::handler!(get_vworld_key), read)
        .route(
            simi_http::handler!(put_vworld_key),
            change("platform.vworld_key.put"),
        )
        .route(
            simi_http::handler!(delete_vworld_key),
            change("platform.vworld_key.delete"),
        )
        .route(
            simi_http::handler!(test_vworld_key),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("changes nothing; sends the stored key to VWorld only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(Arc::new(host))
}

/// Every check of the GCS host, one row each. Only reads.
#[utoipa::path(get, path = "/system-check", responses((status = 200, body = SystemCheckReport)))]
async fn get_system_check(State(host): State<Shared>) -> Json<SystemCheckReport> {
    Json(host.system_check.run().await)
}

#[derive(Debug, Serialize, ToSchema)]
struct NetworkAdapters {
    adapters: Vec<NetworkAdapter>,
}

/// This PC's network adapters and their addresses.
#[utoipa::path(
    get,
    path = "/network-adapters",
    responses(
        (status = 200, body = NetworkAdapters),
        (status = 503, description = "`adapters_unavailable`: the OS did not list them"),
    ),
)]
async fn get_network_adapters(State(_): State<Shared>) -> Result<Json<NetworkAdapters>, ApiError> {
    let adapters = tokio::task::spawn_blocking(network::adapters)
        .await
        .map_err(|_| AdaptersUnavailable)?
        .map_err(|error| {
            tracing::warn!(%error, "the network adapters could not be listed");
            AdaptersUnavailable
        })?;
    Ok(Json(NetworkAdapters { adapters }))
}

pub(crate) struct AdaptersUnavailable;

impl DomainError for AdaptersUnavailable {
    fn code(&self) -> &'static str {
        "adapters_unavailable"
    }

    fn status(&self) -> StatusCode {
        StatusCode::SERVICE_UNAVAILABLE
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// Where the install token is and who can read it. Never its value.
#[utoipa::path(get, path = "/install-token", responses((status = 200, body = InstallTokenReport)))]
async fn get_install_token(State(host): State<Shared>) -> Json<InstallTokenReport> {
    let path = host.install_token.clone();
    let report = tokio::task::spawn_blocking(move || install_token::inspect(&path))
        .await
        .expect("inspect does not panic");
    Json(report)
}

/// Whether a VWorld key is stored. Never the key.
#[utoipa::path(get, path = "/vworld-key", responses((status = 200, body = VworldKeyView)))]
async fn get_vworld_key(State(host): State<Shared>) -> Json<VworldKeyView> {
    Json(host.vworld.view().await)
}

/// Stores the VWorld key in the secrets file. Answers only that it is set.
#[utoipa::path(
    put,
    path = "/vworld-key",
    request_body = VworldKeyWrite,
    responses(
        (status = 200, body = VworldKeyView),
        (status = 422, description = "`vworld_key_malformed`; `params.reason` is `empty` or `malformed`"),
        (status = 503, description = "`secrets_unavailable`: the secrets file could not be written"),
    ),
)]
async fn put_vworld_key(
    State(host): State<Shared>,
    Json(body): Json<VworldKeyWrite>,
) -> Result<Json<VworldKeyView>, ApiError> {
    Ok(Json(host.vworld.store(&body.key).await?))
}

/// Removes the VWorld key.
#[utoipa::path(
    delete,
    path = "/vworld-key",
    responses(
        (status = 200, body = VworldKeyView),
        (status = 503, description = "`secrets_unavailable`: the secrets file could not be written"),
    ),
)]
async fn delete_vworld_key(State(host): State<Shared>) -> Result<Json<VworldKeyView>, ApiError> {
    Ok(Json(host.vworld.clear().await?))
}

/// Asks VWorld for one tile with the stored key and says how it went.
#[utoipa::path(post, path = "/vworld-key/test", responses((status = 200, body = VworldTest)))]
async fn test_vworld_key(State(host): State<Shared>) -> Json<VworldTest> {
    Json(host.vworld.test().await)
}
