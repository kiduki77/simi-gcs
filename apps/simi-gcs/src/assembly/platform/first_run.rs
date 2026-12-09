//! The first-run wizard (PLT-10). The server owns the steps and their order, and each step
//! applies what it saves at once: a link starts, the video document is read live, the map key is
//! stored and tried. Only the HTTP bind address waits for a restart, and that restart, like the
//! reset of the wizard, goes through `ArmedGuard` for every vehicle the GCS knows.
//!
//! Before any admin exists nobody can log in, so one route answers without a session: whether
//! the first admin is still needed, and while it is, where the install token is and who can read
//! it. Never the token. Once an admin exists that route says only `admin_needed: false`, and the
//! whole wizard needs an admin session.

use std::collections::BTreeSet;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use accounts::Accounts;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ops_api::{ArmedGuard, BlockReason, Blocker, GuardDecision, GuardScope, GuardSite};
use ops_link::LinkBook;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes,
};
use simi_secrets::Secret;
use simi_store::rusqlite::{self, Connection};
use simi_store::{Durability, MigrationSet, Store, StoreError};
use tokio::sync::{Mutex, watch};
use utoipa::ToSchema;

use super::install_token::{self, InstallTokenState};
use super::settings::{
    SectionSettings, Settings, SettingsDoc, SettingsError, SettingsSection, VideoSettings,
};
use super::vworld::{Vworld, VworldTest};
use crate::assembly::links::{LinkEndpointBody, LinksError, actor_name};
use crate::config::{GcsConfig, PortRange};

/// The `first_run_steps` table.
pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("platform_first_run", ["0002_first_run"]);

/// The exit code of a process that stopped to be started again. The service manager restarts
/// it; `simi-gcs serve` run by hand just ends.
pub const RESTART_EXIT_CODE: u8 = 75;

/// The most names `hostnames` may hold.
const MAX_HOSTNAMES: usize = 16;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FirstRunStep {
    /// The first admin exists and has seen where the install token is.
    Admin,
    /// The address the HTTP listener binds and the names browsers may use.
    Network,
    /// The fixed MAVLink links.
    Link,
    Video,
    /// The VWorld key.
    Map,
    Done,
}

impl FirstRunStep {
    const ALL: [FirstRunStep; 6] = [
        FirstRunStep::Admin,
        FirstRunStep::Network,
        FirstRunStep::Link,
        FirstRunStep::Video,
        FirstRunStep::Map,
        FirstRunStep::Done,
    ];

    fn id(self) -> &'static str {
        match self {
            FirstRunStep::Admin => "admin",
            FirstRunStep::Network => "network",
            FirstRunStep::Link => "link",
            FirstRunStep::Video => "video",
            FirstRunStep::Map => "map",
            FirstRunStep::Done => "done",
        }
    }

    fn of(id: &str) -> Option<FirstRunStep> {
        FirstRunStep::ALL.into_iter().find(|step| step.id() == id)
    }
}

/// Asks `serve` to stop and exit with [`RESTART_EXIT_CODE`].
#[derive(Clone)]
pub struct RestartRequest(Arc<watch::Sender<bool>>);

impl RestartRequest {
    /// The request, and the receiver `serve` waits on. It turns `true` once.
    pub fn new() -> (RestartRequest, watch::Receiver<bool>) {
        let (sender, receiver) = watch::channel(false);
        (RestartRequest(Arc::new(sender)), receiver)
    }

    fn request(&self) {
        self.0.send_replace(true);
    }
}

/// What the HTTP listener binds and answers to: the part of `var/gcs-config.json` the network
/// step writes, read at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkBinding {
    pub listen: IpAddr,
    pub hostnames: Vec<String>,
}

impl NetworkBinding {
    pub fn of(config: &GcsConfig) -> NetworkBinding {
        NetworkBinding {
            listen: config.listen,
            hostnames: config.hostnames.clone(),
        }
    }
}

/// Everything the wizard applies through. Cheap to clone.
#[derive(Clone)]
pub struct FirstRun {
    pub store: Store,
    pub accounts: Accounts,
    pub settings: Settings,
    pub vworld: Vworld,
    pub book: Arc<LinkBook>,
    /// UDP ports a listening link may bind.
    pub udp_ports: PortRange,
    pub guard: ArmedGuard,
    /// `var/install-token`.
    pub install_token: PathBuf,
    /// `var/gcs-config.json`.
    pub config: PathBuf,
    /// The binding this process started with.
    pub booted: NetworkBinding,
    pub restart: RestartRequest,
    /// One writer of `gcs-config.json` at a time.
    pub config_writes: Arc<Mutex<()>>,
    /// The last look at the install token and when it was taken. A login screen polls the
    /// public route, and each fresh look runs `icacls` on Windows.
    pub install_token_seen: Arc<Mutex<Option<(Instant, PublicInstallToken)>>>,
}

/// How long one look at the install token answers the public route.
const INSTALL_TOKEN_FRESH: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize, ToSchema)]
pub struct FirstRunStepView {
    pub step: FirstRunStep,
    pub done: bool,
}

/// The wizard's progress.
#[derive(Debug, Serialize, ToSchema)]
pub struct FirstRunView {
    /// Every step, in order.
    pub steps: Vec<FirstRunStepView>,
    /// The step to do now; `null` once `done` is done.
    pub next: Option<FirstRunStep>,
    /// `gcs-config.json` binds differently from this process. `POST /first-run/restart`
    /// applies it.
    pub restart_required: bool,
}

/// What the login screen needs before anyone can log in.
#[derive(Debug, Serialize, ToSchema)]
pub struct FirstRunAdminView {
    pub admin_needed: bool,
    /// Where the install token is and who can read it, never its value. `null` once an admin
    /// exists.
    pub install_token: Option<PublicInstallToken>,
}

/// The install token as anyone may see it before the first admin exists. The path is relative
/// to the GCS root, so it does not carry the Windows account name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PublicInstallToken {
    /// `var/install-token`.
    pub path: String,
    pub state: InstallTokenState,
    /// Who else can read it. Present only when `state` is `exposed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposed_to: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AdminStep {
    /// Must be `true`: the admin has seen where the install token is and who can read it.
    pub security_acknowledged: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkStep {
    /// Loopback, `0.0.0.0` or `::` (every adapter), or an address of one of this PC's adapters.
    #[schema(value_type = String)]
    pub listen: IpAddr,
    /// The names and addresses browsers on other PCs reach this GCS by, besides loopback.
    pub hostnames: Vec<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkStep {
    /// The fixed links, exactly. Ones not listed are removed, unless that strands a vehicle
    /// that may be armed.
    pub endpoints: Vec<LinkEndpointBody>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MapStep {
    /// Stored and tried at once. `null` keeps the key as it is, for a site with no internet.
    #[schema(value_type = Option<String>)]
    pub vworld_key: Option<Secret>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MapStepView {
    /// How one tile with the stored key went; `null` when no key was sent.
    pub test: Option<VworldTest>,
    pub progress: FirstRunView,
}

impl FirstRun {
    /// The wizard of a GCS whose data lives in `var`, started with `booted`.
    pub fn new(
        accounts: Accounts,
        host: &super::Host,
        ops: &crate::assembly::ops::Ops,
        var: &Path,
        booted: NetworkBinding,
        restart: RestartRequest,
    ) -> FirstRun {
        let store = host.system_check.store.clone();
        FirstRun {
            settings: Settings::new(store.clone()),
            store,
            accounts,
            vworld: host.vworld.clone(),
            book: Arc::clone(&ops.book),
            udp_ports: ops.udp_ports,
            guard: ops.guard.clone(),
            install_token: host.install_token.clone(),
            config: var.join("gcs-config.json"),
            booted,
            restart,
            config_writes: Arc::default(),
            install_token_seen: Arc::default(),
        }
    }

    async fn public_install_token(&self) -> PublicInstallToken {
        let mut seen = self.install_token_seen.lock().await;
        if let Some((at, shown)) = seen.as_ref()
            && at.elapsed() < INSTALL_TOKEN_FRESH
        {
            return shown.clone();
        }
        let path = self.install_token.clone();
        let report = tokio::task::spawn_blocking(move || install_token::inspect(&path))
            .await
            .expect("inspect does not panic");
        let name = self.install_token.file_name().unwrap_or_default();
        let shown = PublicInstallToken {
            path: format!("var/{}", name.to_string_lossy()),
            state: report.state,
            exposed_to: (report.state == InstallTokenState::Exposed).then_some(report.exposed_to),
        };
        *seen = Some((Instant::now(), shown.clone()));
        shown
    }

    async fn done_steps(&self) -> Result<BTreeSet<FirstRunStep>, FirstRunError> {
        Ok(self.store.read(done_steps).await?)
    }

    async fn view(&self) -> Result<FirstRunView, FirstRunError> {
        let done = self.done_steps().await?;
        let config = self.config.clone();
        let saved = tokio::task::spawn_blocking(move || GcsConfig::load(&config))
            .await
            .expect("loading the config does not panic");
        let restart_required = match saved {
            Ok(config) => NetworkBinding::of(&config) != self.booted,
            Err(error) => {
                tracing::warn!(%error, "gcs-config.json does not read back");
                false
            }
        };
        Ok(FirstRunView {
            steps: FirstRunStep::ALL
                .into_iter()
                .map(|step| FirstRunStepView {
                    step,
                    done: done.contains(&step),
                })
                .collect(),
            next: FirstRunStep::ALL
                .into_iter()
                .find(|step| !done.contains(step)),
            restart_required,
        })
    }

    /// Refuses a step while the wizard is complete or an earlier step is not done.
    async fn open(&self, step: FirstRunStep) -> Result<(), FirstRunError> {
        let done = self.done_steps().await?;
        if done.contains(&FirstRunStep::Done) {
            return Err(FirstRunError::Complete);
        }
        let missing = FirstRunStep::ALL
            .into_iter()
            .take_while(|earlier| *earlier != step)
            .find(|earlier| !done.contains(earlier));
        match missing {
            Some(next) => Err(FirstRunError::OutOfOrder { next }),
            None => Ok(()),
        }
    }

    async fn finish(
        &self,
        step: FirstRunStep,
        actor: &Actor,
    ) -> Result<FirstRunView, FirstRunError> {
        let by = actor_name(actor);
        let at = unix_ms();
        self.store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "INSERT INTO first_run_steps (step, done_at, done_by) VALUES (?1, ?2, ?3)
                     ON CONFLICT (step) DO UPDATE
                     SET done_at = excluded.done_at, done_by = excluded.done_by",
                    (step.id(), at, by),
                )
                .map_err(StoreError::from)
            })
            .await?;
        self.view().await
    }

    /// Writes `binding` into `gcs-config.json`, keeping every other field as the file has it.
    async fn write_binding(&self, binding: NetworkBinding) -> Result<(), FirstRunError> {
        let _writing = self.config_writes.lock().await;
        let path = self.config.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let mut config = GcsConfig::load(&path).map_err(|error| error.to_string())?;
            config.listen = binding.listen;
            config.hostnames = binding.hostnames;
            let mut text = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
            text.push('\n');
            let staging = path.with_extension("json.staging");
            let mut file = std::fs::File::create(&staging).map_err(|error| error.to_string())?;
            file.write_all(text.as_bytes())
                .and_then(|()| file.sync_all())
                .map_err(|error| error.to_string())?;
            drop(file);
            std::fs::rename(&staging, &path).map_err(|error| error.to_string())
        })
        .await
        .expect("writing the config does not panic")
        .map_err(|error| {
            tracing::error!(%error, "gcs-config.json not written");
            FirstRunError::ConfigUnwritable
        })
    }

    /// Every vehicle the GCS knows must be clear for `site`.
    fn clear_for(&self, site: GuardSite) -> Result<(), FirstRunError> {
        match self.guard.check(site, &GuardScope::AllVehicles) {
            GuardDecision::Clear => Ok(()),
            GuardDecision::Blocked(blockers) => Err(FirstRunError::Blocked(blockers)),
        }
    }

    /// Stops the GCS to start it again, unless a vehicle may be armed (`FirstRunRestart`).
    pub fn restart(&self) -> Result<(), FirstRunError> {
        self.clear_for(GuardSite::FirstRunRestart)?;
        tracing::info!("restarting to apply the network binding");
        self.restart.request();
        Ok(())
    }

    /// Opens the wizard again from its first step, unless a vehicle may be armed
    /// (`FirstRunReset`). Accounts, links, settings, and the GCS identity stay.
    pub async fn reset(&self) -> Result<FirstRunView, FirstRunError> {
        self.clear_for(GuardSite::FirstRunReset)?;
        self.store
            .write(Durability::Critical, |tx| {
                tx.execute("DELETE FROM first_run_steps", [])
                    .map_err(StoreError::from)
            })
            .await?;
        self.view().await
    }
}

fn done_steps(conn: &Connection) -> Result<BTreeSet<FirstRunStep>, StoreError> {
    let mut statement = conn.prepare("SELECT step FROM first_run_steps")?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids.iter().filter_map(|id| FirstRunStep::of(id)).collect())
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// A host name or address a browser may put in `Host`: 1 to 253 characters of letters, digits,
/// `-` and `.`, or an IPv6 address. Lowercased.
fn hostname(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.parse::<std::net::Ipv6Addr>().is_ok() {
        return Some(name.to_owned());
    }
    let valid = (1..=253).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    valid.then(|| name.to_ascii_lowercase())
}

async fn listen_allowed(listen: IpAddr) -> Result<bool, FirstRunError> {
    if listen.is_loopback() || listen.is_unspecified() {
        return Ok(true);
    }
    let adapters = tokio::task::spawn_blocking(super::network::adapters)
        .await
        .expect("listing adapters does not panic")
        .map_err(|error| {
            tracing::warn!(%error, "the network adapters could not be listed");
            FirstRunError::AdaptersUnavailable
        })?;
    Ok(adapters
        .iter()
        .flat_map(|adapter| &adapter.addresses)
        .any(|address| address.ip == listen))
}

pub fn routes(first_run: FirstRun) -> Routes {
    let step = |name| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(EventKind::setting(name)),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(
            simi_http::handler!(get_first_run_admin),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(get_first_run),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(post_admin_step),
            step("platform.first_run.admin"),
        )
        .route(
            simi_http::handler!(post_network_step),
            step("platform.first_run.network"),
        )
        .route(
            simi_http::handler!(post_link_step),
            step("platform.first_run.link"),
        )
        .route(
            simi_http::handler!(post_video_step),
            step("platform.first_run.video"),
        )
        .route(
            simi_http::handler!(post_map_step),
            step("platform.first_run.map"),
        )
        .route(
            simi_http::handler!(post_done_step),
            step("platform.first_run.done"),
        )
        .route(
            simi_http::handler!(post_restart),
            step("platform.first_run.restart"),
        )
        .route(
            simi_http::handler!(post_reset),
            step("platform.first_run.reset"),
        )
        .with_state(Arc::new(first_run))
}

type Shared = Arc<FirstRun>;

/// Whether the first admin is still needed and, while it is, where the install token is. No
/// session needed: before the first admin nobody can log in.
#[utoipa::path(get, path = "/first-run/admin", responses((status = 200, body = FirstRunAdminView)))]
async fn get_first_run_admin(
    State(first_run): State<Shared>,
) -> Result<Json<FirstRunAdminView>, ApiError> {
    let admin_needed = first_run
        .accounts
        .first_admin_needed()
        .await
        .map_err(|_| FirstRunError::StoreUnavailable)?;
    let install_token = if admin_needed {
        Some(first_run.public_install_token().await)
    } else {
        None
    };
    Ok(Json(FirstRunAdminView {
        admin_needed,
        install_token,
    }))
}

/// The wizard's steps, which are done, and which comes next.
#[utoipa::path(get, path = "/first-run", responses((status = 200, body = FirstRunView)))]
async fn get_first_run(State(first_run): State<Shared>) -> Result<Json<FirstRunView>, ApiError> {
    Ok(Json(first_run.view().await?))
}

/// Finishes the admin step once the admin acknowledges where the install token is.
#[utoipa::path(
    post,
    path = "/first-run/admin",
    request_body = AdminStep,
    responses(
        (status = 200, body = FirstRunView),
        (status = 409, description = "`first_run_complete`, or `first_run_step_out_of_order` with `params.next`"),
        (status = 422, description = "`security_not_acknowledged`"),
    ),
)]
async fn post_admin_step(
    actor: Actor,
    State(first_run): State<Shared>,
    Json(body): Json<AdminStep>,
) -> Result<Json<FirstRunView>, ApiError> {
    first_run.open(FirstRunStep::Admin).await?;
    if !body.security_acknowledged {
        return Err(FirstRunError::SecurityNotAcknowledged.into());
    }
    Ok(Json(first_run.finish(FirstRunStep::Admin, &actor).await?))
}

/// Saves the HTTP binding to `gcs-config.json`. It applies at the next start;
/// `restart_required` says whether that differs from now.
#[utoipa::path(
    post,
    path = "/first-run/network",
    request_body = NetworkStep,
    responses(
        (status = 200, body = FirstRunView),
        (status = 409, description = "`first_run_complete`, or `first_run_step_out_of_order` with `params.next`"),
        (status = 422, description = "`invalid_network`; `params.field` is `listen` or `hostnames`"),
        (status = 503, description = "`config_unwritable` or `adapters_unavailable`"),
    ),
)]
async fn post_network_step(
    actor: Actor,
    State(first_run): State<Shared>,
    Json(body): Json<NetworkStep>,
) -> Result<Json<FirstRunView>, ApiError> {
    first_run.open(FirstRunStep::Network).await?;
    if !listen_allowed(body.listen).await? {
        return Err(FirstRunError::InvalidNetwork { field: "listen" }.into());
    }
    if body.hostnames.len() > MAX_HOSTNAMES {
        return Err(FirstRunError::InvalidNetwork { field: "hostnames" }.into());
    }
    let mut hostnames = Vec::new();
    for raw in &body.hostnames {
        let name = hostname(raw).ok_or(FirstRunError::InvalidNetwork { field: "hostnames" })?;
        if !hostnames.contains(&name) {
            hostnames.push(name);
        }
    }
    first_run
        .write_binding(NetworkBinding {
            listen: body.listen,
            hostnames,
        })
        .await?;
    Ok(Json(first_run.finish(FirstRunStep::Network, &actor).await?))
}

/// Makes the fixed MAVLink links exactly these, at once. A fixed link whose removal leaves a
/// vehicle that may be armed with no route is refused, and then nothing changes.
#[utoipa::path(
    post,
    path = "/first-run/link",
    request_body = LinkStep,
    responses(
        (status = 200, body = FirstRunView),
        (status = 409, description = "`maintenance_blocked` with `params.blockers`, `duplicate_link`, `first_run_complete`, or `first_run_step_out_of_order`"),
        (status = 422, description = "`invalid_link_endpoint` with `params.field`"),
    ),
)]
async fn post_link_step(
    actor: Actor,
    State(first_run): State<Shared>,
    Json(body): Json<LinkStep>,
) -> Result<Json<FirstRunView>, ApiError> {
    first_run.open(FirstRunStep::Link).await?;
    let endpoints = body
        .endpoints
        .iter()
        .map(|endpoint| endpoint.parse(first_run.udp_ports))
        .collect::<Result<Vec<_>, LinksError>>()?;
    first_run
        .book
        .set_fixed(&endpoints, &actor_name(&actor))
        .await
        .map_err(LinksError::from)?;
    Ok(Json(first_run.finish(FirstRunStep::Link, &actor).await?))
}

/// Saves the video settings section. Nothing holds a copy from start, so it applies at once.
#[utoipa::path(
    post,
    path = "/first-run/video",
    request_body = VideoSettings,
    responses(
        (status = 200, body = FirstRunView),
        (status = 409, description = "`first_run_complete`, or `first_run_step_out_of_order` with `params.next`"),
        (status = 422, description = "`invalid_settings`; `params` holds the field errors"),
    ),
)]
async fn post_video_step(
    actor: Actor,
    State(first_run): State<Shared>,
    Json(body): Json<VideoSettings>,
) -> Result<Json<FirstRunView>, ApiError> {
    first_run.open(FirstRunStep::Video).await?;
    let settings = SectionSettings::Video(body.validate().map_err(SettingsError::Invalid)?);
    let current = first_run.settings.read(SettingsSection::Video).await?;
    first_run
        .settings
        .write(actor.clone(), current.version, settings)
        .await?;
    Ok(Json(first_run.finish(FirstRunStep::Video, &actor).await?))
}

/// Stores the VWorld key, when one is sent, and tries one tile with it. The step is done
/// whatever the tile answers, so a site with no internet still finishes.
#[utoipa::path(
    post,
    path = "/first-run/map",
    request_body = MapStep,
    responses(
        (status = 200, body = MapStepView),
        (status = 409, description = "`first_run_complete`, or `first_run_step_out_of_order` with `params.next`"),
        (status = 422, description = "`vworld_key_malformed`"),
    ),
)]
async fn post_map_step(
    actor: Actor,
    State(first_run): State<Shared>,
    Json(body): Json<MapStep>,
) -> Result<Json<MapStepView>, ApiError> {
    first_run.open(FirstRunStep::Map).await?;
    let test = match &body.vworld_key {
        Some(key) => {
            first_run.vworld.store(key).await?;
            Some(first_run.vworld.test().await)
        }
        None => None,
    };
    let progress = first_run.finish(FirstRunStep::Map, &actor).await?;
    Ok(Json(MapStepView { test, progress }))
}

/// Completes the wizard once every other step is done.
#[utoipa::path(
    post,
    path = "/first-run/done",
    responses(
        (status = 200, body = FirstRunView),
        (status = 409, description = "`first_run_complete`, or `first_run_step_out_of_order` with `params.next`"),
    ),
)]
async fn post_done_step(
    actor: Actor,
    State(first_run): State<Shared>,
) -> Result<Json<FirstRunView>, ApiError> {
    first_run.open(FirstRunStep::Done).await?;
    Ok(Json(first_run.finish(FirstRunStep::Done, &actor).await?))
}

/// Stops the GCS so the service manager starts it again with the saved binding. Refused while
/// any vehicle the GCS knows is armed or not known to be disarmed.
#[utoipa::path(
    post,
    path = "/first-run/restart",
    responses(
        (status = 202, description = "Stopping; it exits once open requests finish"),
        (status = 409, description = "`maintenance_blocked`; `params.blockers` lists each vehicle and why"),
    ),
)]
async fn post_restart(State(first_run): State<Shared>) -> Result<StatusCode, ApiError> {
    first_run.restart()?;
    Ok(StatusCode::ACCEPTED)
}

/// Opens the wizard again from its first step. Refused while any vehicle the GCS knows is
/// armed or not known to be disarmed.
#[utoipa::path(
    post,
    path = "/first-run/reset",
    responses(
        (status = 200, body = FirstRunView),
        (status = 409, description = "`maintenance_blocked`; `params.blockers` lists each vehicle and why"),
    ),
)]
async fn post_reset(State(first_run): State<Shared>) -> Result<Json<FirstRunView>, ApiError> {
    Ok(Json(first_run.reset().await?))
}

/// One refused vehicle in `params.blockers`: `{ "sysid": 3, "reason": "armed" }`.
pub(crate) fn blockers_param(blockers: &[Blocker]) -> Value {
    Value::Array(
        blockers
            .iter()
            .map(|blocker| {
                let reason = match blocker.reason {
                    BlockReason::Armed => "armed",
                    BlockReason::ArmedUnknown => "armed_unknown",
                    BlockReason::Stale => "stale",
                    BlockReason::LinkLost => "link_lost",
                };
                json!({ "sysid": blocker.sysid.get(), "reason": reason })
            })
            .collect(),
    )
}

#[derive(Debug)]
pub enum FirstRunError {
    /// The `done` step is done. Reset opens the wizard again.
    Complete,
    /// `next` is the first step still to do.
    OutOfOrder {
        next: FirstRunStep,
    },
    SecurityNotAcknowledged,
    InvalidNetwork {
        field: &'static str,
    },
    AdaptersUnavailable,
    ConfigUnwritable,
    /// Appendix B refuses these vehicles. Nothing changed.
    Blocked(Vec<Blocker>),
    StoreUnavailable,
}

impl From<StoreError> for FirstRunError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "first-run store failed");
        FirstRunError::StoreUnavailable
    }
}

impl DomainError for FirstRunError {
    fn code(&self) -> &'static str {
        match self {
            FirstRunError::Complete => "first_run_complete",
            FirstRunError::OutOfOrder { .. } => "first_run_step_out_of_order",
            FirstRunError::SecurityNotAcknowledged => "security_not_acknowledged",
            FirstRunError::InvalidNetwork { .. } => "invalid_network",
            FirstRunError::AdaptersUnavailable => "adapters_unavailable",
            FirstRunError::ConfigUnwritable => "config_unwritable",
            FirstRunError::Blocked(_) => "maintenance_blocked",
            FirstRunError::StoreUnavailable => "store_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            FirstRunError::Complete
            | FirstRunError::OutOfOrder { .. }
            | FirstRunError::Blocked(_) => StatusCode::CONFLICT,
            FirstRunError::SecurityNotAcknowledged | FirstRunError::InvalidNetwork { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            FirstRunError::AdaptersUnavailable
            | FirstRunError::ConfigUnwritable
            | FirstRunError::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            FirstRunError::OutOfOrder { next } => {
                params.insert("next".into(), next.id().into());
            }
            FirstRunError::InvalidNetwork { field } => {
                params.insert("field".into(), (*field).into());
            }
            FirstRunError::Blocked(blockers) => {
                params.insert("blockers".into(), blockers_param(blockers));
            }
            _ => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ops_api::{
        Armed, ArmedBasis, Availabilities, Availability, FleetSnapshot, Fresh, IdentityState,
        LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock, VehicleOrigin,
        VehicleSnapshot, VehicleStates,
    };
    use simi_http::Role;

    use super::*;
    use crate::assembly::ops::Ops;

    struct Vehicles(watch::Sender<FleetSnapshot>);

    impl Vehicles {
        fn set(&self, id: u8, armed: Option<Armed>) {
            let now = Stamp::now();
            let sysid = Sysid::new(id).unwrap();
            let route = RouteSummary {
                link: LinkId::new(1),
                autopilot_component: 1,
                priority: Priority(10),
                signed: false,
            };
            let unobserved = VehicleSnapshot::unobserved(
                sysid,
                VehicleOrigin::Real,
                LinkState::Alive {
                    route,
                    last_heartbeat: now,
                },
                IdentityState::Ok,
                Availabilities::from_fn(|_| Availability::Allowed),
                now,
            );
            let vehicle = match armed {
                Some(armed) => VehicleSnapshot {
                    armed: Fresh::observed((armed, ArmedBasis::Telemetry), now),
                    ..unobserved
                },
                None => unobserved,
            };
            self.0.send_modify(|fleet| {
                let mut next: BTreeMap<_, _> = (**fleet).clone();
                next.insert(sysid, Arc::new(vehicle));
                *fleet = Arc::new(next);
            });
        }
    }

    impl VehicleStates for Vehicles {
        fn snapshot(&self, sysid: Sysid) -> Option<Arc<ops_api::VehicleSnapshot>> {
            self.0.borrow().get(&sysid).cloned()
        }

        fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
            self.0.subscribe()
        }
    }

    struct Wizard {
        first_run: FirstRun,
        vehicles: Arc<Vehicles>,
        restart_requested: watch::Receiver<bool>,
        _dir: tempfile::TempDir,
    }

    async fn wizard() -> Wizard {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[
                simi_http::MIGRATIONS,
                accounts::MIGRATIONS,
                ops_link::MIGRATIONS,
                ops_records::MIGRATIONS,
                ops_vehicle::fence::MIGRATIONS,
                super::super::settings::MIGRATIONS,
                MIGRATIONS,
            ])
            .await
            .unwrap();
        let config = GcsConfig::default();
        let ops = Ops::start(
            store.clone(),
            config.mavlink_ports,
            Arc::new(|sysid: Sysid| sysid.get().to_string()),
            crate::assembly::ops::SigningStart::default(),
        )
        .await
        .unwrap();
        let vehicles = Arc::new(Vehicles(watch::channel(FleetSnapshot::default()).0));
        let secrets = simi_secrets::Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
        let host = super::super::Host::new(store.clone(), dir.path(), Vec::new(), secrets);
        let accounts = Accounts::new(
            store,
            accounts::Config {
                install_token: host.install_token.clone(),
                secure_cookie: false,
                resync_every: accounts::RESYNC_EVERY,
            },
        );
        let (restart, restart_requested) = RestartRequest::new();
        let first_run = FirstRun {
            guard: ArmedGuard::new(vehicles.clone(), Arc::new(SystemClock)),
            ..FirstRun::new(
                accounts,
                &host,
                &ops,
                dir.path(),
                NetworkBinding::of(&config),
                restart,
            )
        };
        Wizard {
            first_run,
            vehicles,
            restart_requested,
            _dir: dir,
        }
    }

    fn admin() -> Actor {
        Actor::User {
            id: 1,
            username: "admin".into(),
            role: Role::Admin,
        }
    }

    fn refused(result: Result<impl std::fmt::Debug, FirstRunError>) -> Vec<(u8, BlockReason)> {
        match result {
            Err(FirstRunError::Blocked(blockers)) => blockers
                .iter()
                .map(|blocker| (blocker.sysid.get(), blocker.reason))
                .collect(),
            other => panic!("expected the guard to refuse, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn b_site_first_run_restart() {
        let wizard = wizard().await;
        wizard.vehicles.set(1, Some(Armed::Disarmed));
        wizard.vehicles.set(2, Some(Armed::Armed));
        wizard.vehicles.set(3, None);
        assert_eq!(
            refused(wizard.first_run.restart()),
            [(2, BlockReason::Armed), (3, BlockReason::ArmedUnknown)],
            "every vehicle the GCS knows is checked, and each refusal says why"
        );
        assert!(
            !*wizard.restart_requested.borrow(),
            "a refused restart stays up"
        );

        wizard.vehicles.set(2, Some(Armed::Disarmed));
        wizard.vehicles.set(3, Some(Armed::Disarmed));
        wizard.first_run.restart().unwrap();
        assert!(*wizard.restart_requested.borrow());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn b_site_first_run_reset() {
        let wizard = wizard().await;
        for step in [FirstRunStep::Admin, FirstRunStep::Network] {
            wizard.first_run.open(step).await.unwrap();
            wizard.first_run.finish(step, &admin()).await.unwrap();
        }
        wizard.vehicles.set(5, Some(Armed::Armed));
        assert_eq!(
            refused(wizard.first_run.reset().await),
            [(5, BlockReason::Armed)]
        );
        assert_eq!(
            wizard.first_run.view().await.unwrap().next,
            Some(FirstRunStep::Link),
            "a refused reset keeps the progress"
        );

        wizard.vehicles.set(5, Some(Armed::Disarmed));
        let view = wizard.first_run.reset().await.unwrap();
        assert_eq!(view.next, Some(FirstRunStep::Admin));
        assert!(view.steps.iter().all(|step| !step.done));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn steps_go_in_order_and_close_once_done() {
        let wizard = wizard().await;
        let first_run = &wizard.first_run;
        assert!(matches!(
            first_run.open(FirstRunStep::Link).await,
            Err(FirstRunError::OutOfOrder {
                next: FirstRunStep::Admin
            })
        ));
        for step in FirstRunStep::ALL {
            first_run.open(step).await.unwrap();
            first_run.finish(step, &admin()).await.unwrap();
        }
        let view = first_run.view().await.unwrap();
        assert_eq!(view.next, None);
        assert!(!view.restart_required);
        assert!(matches!(
            first_run.open(FirstRunStep::Network).await,
            Err(FirstRunError::Complete)
        ));
    }

    #[test]
    fn hostnames_are_names_or_ipv6_addresses() {
        assert_eq!(hostname(" GCS-PC.local "), Some("gcs-pc.local".into()));
        assert_eq!(hostname("fe80::1"), Some("fe80::1".into()));
        for bad in ["", "gcs pc", "gcs:8000", "gcs/x", &"a".repeat(254)] {
            assert_eq!(hostname(bad), None, "{bad}");
        }
    }
}
