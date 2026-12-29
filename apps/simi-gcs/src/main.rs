mod assembly;
mod config;
mod install_token;
mod logging;
mod service;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use accounts::Accounts;
use assistant::voice;
use catalog::Catalog;
use fleet_agent::FleetAgent;
use fleet_agent::discovery::Discovery;
use fleet_config::{Profiles, VehicleConfigs};
use fleet_models::FleetModels;
use fleet_registry::Registry;
use simi_identity::GcsIdentity;
use simi_store::{MigrationSet, Store};
use tokio::sync::watch;

use crate::assembly::agents::{AgentPairing, AgentProvisioners, ConfigCompanions, RegistryAgents};
use crate::assembly::ops::{ManagerSigning, Ops, SigningStart};
use crate::assembly::platform::Host;
use crate::assembly::platform::backup::export::{ExportParts, Exports};
use crate::assembly::platform::backup::{BackupParts, Backups};
use crate::assembly::platform::first_run::{
    FirstRun, NetworkBinding, RESTART_EXIT_CODE, RestartRequest,
};
use crate::assembly::platform::health::{Health, ScrapeToken};
use crate::assembly::platform::inbox::Inbox;
use crate::assembly::platform::listener::{self, LinksHeard, ListenerState, Stop, WatchedListener};
use crate::assembly::platform::model_files::{ModelFiles, ModelFilesParts};
use crate::assembly::platform::quit_check::{QuitCheckParts, QuitChecker};
use crate::assembly::platform::restore::{self, ApplyOutcome, RestoreParts, Restores};
use crate::assembly::platform::retention::{Retention, RetentionParts};
use crate::assembly::platform::system_check::{PortRole, Protocol, WatchedPort};
use crate::assembly::platform::upgrade_check::{UpgradeCheckParts, UpgradeChecker};
use crate::assembly::sim_host::{SimHost, SimHostParts, SimMedia};
use crate::assembly::studio_link::{self, StudioLink};
use crate::assembly::{AllowedHosts, Domains};
use crate::config::GcsConfig;

const USAGE: &str = "usage: simi-gcs serve [--root <dir>]
       simi-gcs reset-password <username> [--root <dir>]
       simi-gcs openapi
       simi-gcs error-situations
       simi-gcs service --root <dir>
       simi-gcs lock-check --root <dir>

serve           Serves the GCS. <dir> (default: the current directory) holds
                var/gcs-config.json, var/gcs.db, var/gcs-identity.key,
                var/gcs-secrets.json, var/install-token, the sortie archive
                var/sorties/ with its cache var/sortie-cache.db, and logs/.
                Exits with 75 when an admin asks it to restart.
reset-password  Gives <username> a temporary password, printed once, to be
                changed at next login. Ends their sessions, within 30 s when
                the server is running. Run it at the server's console.
openapi         Prints the OpenAPI document of every route and exits.
error-situations
                Prints each `<error type>\t<situation_id>` claim on
                parity/error_semantics/table.tsv, sorted, and exits.
service         Serves the GCS as the Windows service SimiGCS. Only the
                service manager starts it.
lock-check      Exits 0 when no GCS holds <dir>/var/gcs.lock, 3 when one
                does, and 1 when that cannot be told.";

type Error = Box<dyn std::error::Error>;

/// Every migration set of this binary, in the order `serve` applies them. A restore checks and
/// migrates a backup's database with the same list.
pub(crate) const MIGRATIONS: &[MigrationSet] = &[
    simi_http::MIGRATIONS,
    accounts::MIGRATIONS,
    assistant::MIGRATIONS,
    catalog::MIGRATIONS,
    fleet_config::MIGRATIONS,
    fleet_deploy::MIGRATIONS,
    fleet_models::MIGRATIONS,
    fleet_registry::MIGRATIONS,
    ops_link::MIGRATIONS,
    ops_mission::MIGRATIONS,
    ops_records::MIGRATIONS,
    simi_store::lineage::MIGRATIONS,
    ops_vehicle::fence::MIGRATIONS,
    assembly::platform::settings::MIGRATIONS,
    assembly::platform::first_run::MIGRATIONS,
    assembly::platform::retention::MIGRATIONS,
    assembly::platform::backup::MIGRATIONS,
    assembly::platform::inbox::MIGRATIONS,
    #[cfg(feature = "upgrade-probe")]
    assembly::platform::upgrade_check::PROBE_MIGRATIONS,
];

/// How long the runtime waits, after `main`'s sequence ended, for blocking threads that still
/// run. Only abandoned I/O is left by then, such as a read stuck on a hung share.
const RUNTIME_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Runs `future` on the binary's runtime, built by hand and shut down with
/// [`RUNTIME_SHUTDOWN_TIMEOUT`], so a stuck blocking thread never holds the exit.
fn run<F: Future>(future: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("the tokio runtime starts");
    let output = runtime.block_on(future);
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    output
}

enum Command {
    Serve { root: PathBuf },
    ResetPassword { username: String, root: PathBuf },
    OpenApi,
    ErrorSituations,
    Service { root: PathBuf },
    LockCheck { root: PathBuf },
}

fn parse(args: &[String]) -> Option<Command> {
    match args {
        [command] if command == "serve" => Some(Command::Serve {
            root: PathBuf::from("."),
        }),
        [command, flag, root] if command == "serve" && flag == "--root" => Some(Command::Serve {
            root: PathBuf::from(root),
        }),
        [command, username] if command == "reset-password" => Some(Command::ResetPassword {
            username: username.clone(),
            root: PathBuf::from("."),
        }),
        [command, username, flag, root] if command == "reset-password" && flag == "--root" => {
            Some(Command::ResetPassword {
                username: username.clone(),
                root: PathBuf::from(root),
            })
        }
        [command] if command == "openapi" => Some(Command::OpenApi),
        [command] if command == "error-situations" => Some(Command::ErrorSituations),
        [command, flag, root] if command == "service" && flag == "--root" => {
            Some(Command::Service {
                root: PathBuf::from(root),
            })
        }
        [command, flag, root] if command == "lock-check" && flag == "--root" => {
            Some(Command::LockCheck {
                root: PathBuf::from(root),
            })
        }
        _ => None,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match parse(&args) {
        Some(Command::Serve { root }) => run(serve(&root, ctrl_c(), || {})),
        Some(Command::ResetPassword { username, root }) => {
            run(async { reset_password(&root, &username) }).map(|()| Stopped::Done)
        }
        Some(Command::OpenApi) => run(print_openapi()).map(|()| Stopped::Done),
        Some(Command::ErrorSituations) => {
            print_error_situations();
            Ok(Stopped::Done)
        }
        Some(Command::Service { root }) => return service::run(root),
        Some(Command::LockCheck { root }) => return service::lock_check(&root),
        None => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(Stopped::Done) => ExitCode::SUCCESS,
        Ok(Stopped::ForRestart) => ExitCode::from(RESTART_EXIT_CODE),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn ctrl_c() {
    let _ = tokio::signal::ctrl_c().await;
}

enum Stopped {
    Done,
    /// An admin asked for a restart; the service manager starts the process again.
    ForRestart,
}

/// Serves until `shutdown` completes or an admin asks for a restart. `on_locked` runs once this
/// process holds `var/gcs.lock`, which is when the service reports itself running.
async fn serve(
    root: &Path,
    shutdown: impl Future<Output = ()>,
    on_locked: impl FnOnce(),
) -> Result<Stopped, Error> {
    let var = root.join("var");
    std::fs::create_dir_all(&var)?;
    let _log_writer = logging::init(&root.join("logs"))?;
    let result = serve_logged(root, var, shutdown, on_locked).await;
    if let Err(error) = &result {
        tracing::error!(%error, "simi-gcs stopped");
    }
    result
}

async fn serve_logged(
    root: &Path,
    var: PathBuf,
    shutdown: impl Future<Output = ()>,
    on_locked: impl FnOnce(),
) -> Result<Stopped, Error> {
    // A pending restore swaps its files in before anything below opens one.
    match restore::apply_pending(&var, MIGRATIONS).await? {
        ApplyOutcome::NothingPending => {}
        outcome => tracing::info!(?outcome, "pending restore handled"),
    }
    let config = GcsConfig::load(&var.join("gcs-config.json"))?;

    let secrets = simi_secrets::Secrets::open(var.join("gcs-secrets.json"))?;
    let store = Store::open(&var.join("gcs.db"))?;
    on_locked();
    store.migrate(MIGRATIONS).await?;
    ops_mission::upload::mark_interrupted(&store).await?;
    ops_mission::rehearsal::mark_interrupted(&store).await?;
    let catalog = Catalog::new(store.clone());
    catalog.seed_shipped().await?;
    let registry = Registry::open(store.clone()).await?;
    // No Studio is attached to a GCS that starts.
    let forgotten = registry.forget_sim_vehicles().await?;
    if forgotten > 0 {
        tracing::info!(forgotten, "sim vehicles of the last run forgotten");
    }
    let profiles = Profiles::open(store.clone(), secrets.clone()).await?;
    // Read before any link opens: a link must never run before enforcement applies, nor take a
    // timestamp the last run already accepted.
    let floors = ops_link::LinkStore::new(store.clone())
        .load_signing_floors()
        .await
        .map_err(|_| "signing timestamps in gcs.db unreadable")?;
    let signing = SigningStart {
        table: fleet_config::signing_table(&store, &profiles).await?,
        floors,
    };
    let ops = Ops::start(
        store.clone(),
        config.mavlink_ports,
        namer(&registry),
        signing,
        assembly::ops::vehicle_discovery(&config, IpAddr::V4(Ipv4Addr::UNSPECIFIED)).await?,
    )
    .await?;
    let links_since = tokio::time::Instant::now();
    let links = LinksHeard::new(ops.manager.vehicle_links(), links_since);
    let (sortie_cache, filler) =
        assembly::records::start_sortie_cache(&store, &var, &registry, &ops).await?;
    let agent = FleetAgent::open(
        &var.join("gcs-identity.key"),
        Arc::new(RegistryAgents(registry.clone())),
    )?;
    // No beacon source yet: discovery stays off by default (spec A-25).
    let discovery = Arc::new(Discovery::default());
    let install_token = var.join("install-token");
    let accounts = Accounts::new(
        store.clone(),
        accounts::Config {
            install_token: install_token.clone(),
            secure_cookie: config.tls,
            resync_every: accounts::RESYNC_EVERY,
        },
    );
    let capability_facts = assembly::models::registry_facts(registry.clone(), agent.clone());
    let models = FleetModels::open(
        store.clone(),
        fleet_models::Config {
            artifacts: var.join("model-artifacts"),
            max_upload_bytes: config.model_upload_max_bytes,
        },
        assembly::models::ports(capability_facts.clone(), accounts.clone(), store.clone()),
    )
    .await?;
    let ai_deploy = assembly::ai_deploy::AiDeploy::new(
        registry.clone(),
        models.clone(),
        Some(capability_facts.clone()),
        &var,
    );
    let software_deploy = assembly::software::SoftwareDeploy::new(
        registry.clone(),
        Some(capability_facts.clone()),
        &var,
    );
    let (identity, _) = GcsIdentity::load_or_create(&var.join("gcs-identity.key"))?;
    let identity = Arc::new(identity);
    let transfer = fleet_deploy::Transfer::new(
        store.clone(),
        Arc::new(ops_api::SystemClock),
        transfer_config(&config),
    );
    let transfer_task = transfer.serve(Arc::new(identity.tls_server_config()));
    let configs = vehicle_configs(&store, &profiles, &registry, &agent, &identity, &ops).await?;
    let signings = vehicle_signings(&store, &profiles, &configs, &ops).await?;
    let _ = ops.signings.set(signings.clone());
    let (work_profiles, deploy) = assembly::work_profile::open(
        store.clone(),
        configs.clone(),
        models.clone(),
        ops.guard.clone(),
        transfer.clone(),
        deploy_kinds(&ai_deploy, &software_deploy, &agent),
    )
    .await
    .map_err(|error| format!("deploy engine did not open: {error:?}"))?;
    let software = software_deploy
        .open(
            store.clone(),
            deploy.clone(),
            ops.guard.clone(),
            transfer.clone(),
        )
        .await?;
    let ai_rollouts = ai_deploy
        .rollouts(
            store.clone(),
            deploy.clone(),
            ops.guard.clone(),
            transfer.clone(),
        )
        .with_software(software.clone());
    let ai_control = ai_deploy.control(
        deploy.clone(),
        store.clone(),
        ops.guard.clone(),
        agent.clone(),
    );
    let runs = fleet_config::Runs::open(
        store.clone(),
        configs.clone(),
        profiles.clone(),
        signings.clone(),
        Arc::new(AgentProvisioners {
            registry: registry.clone(),
            agent: agent.clone(),
        }),
        fleet_config::ProvisioningTiming::default(),
    )
    .await?;
    let link = StudioLink::new(&identity, accounts.clone());
    let (listener_state, listener_seen) = watch::channel(ListenerState::Serving);
    let scrape_token = match ScrapeToken::write(&var.join("metrics-token")) {
        Ok(token) => Some(token),
        Err(error) => {
            tracing::warn!(%error, "var/metrics-token not written; only admins can read metrics");
            None
        }
    };
    let health = Health::new(
        store.clone(),
        &ops,
        listener_seen,
        Arc::new(accounts.clone()),
        scrape_token,
    );
    let assistant = assembly::assistant::assistant(
        store.clone(),
        secrets.clone(),
        assembly::assistant::mcp_target(&config),
    );
    assistant.connect_voice(voice::Voice::open(
        voice::VoiceConfig {
            model_dir: var.join("speech-model"),
            synth_deadline: voice::SYNTH_DEADLINE,
        },
        |dir: &Path| {
            voice::SpeechModel::load(dir).map(|model| Box::new(model) as Box<dyn voice::Decoder>)
        },
        Arc::new(voice::LocalVoice),
    ));
    let host = Host::new(store.clone(), &var, watched_ports(&config), secrets);
    let (restart, restart_requested) = RestartRequest::new();
    let first_run = FirstRun::new(
        accounts.clone(),
        &host,
        &ops,
        &var,
        NetworkBinding::of(&config),
        restart.clone(),
    );
    let terrain = assembly::terrain::terrain(
        &var,
        assembly::terrain::Glo30Https::new(
            assembly::platform::settings::Settings::new(store.clone()),
            ops_mission::terrain::GLO30_BASE_URL,
        ),
    );
    let world_packages = assembly::terrain::world_packages(store.clone(), &var, &terrain).await?;
    let judgments = assembly::records::start_judgments(
        &store,
        &var,
        &registry,
        &catalog,
        &ops,
        &sortie_cache,
        Arc::new(assembly::terrain::SortieGround {
            terrain: terrain.clone(),
            packages: world_packages.clone(),
        }),
    )
    .await?;
    let retrievals = assembly::records::retrievals(
        &store,
        &var,
        &registry,
        &agent,
        &ops,
        assembly::records::chained(filler.waker(), judgments.waker()),
    )
    .await?;
    let sortie_archives =
        assembly::records::sortie_archives(&store, &retrievals, &var, &registry, &catalog).await?;
    let field = assembly::field_analysis::open(assembly::field_analysis::FieldParts {
        store: &store,
        root,
        var: &var,
        registry: &registry,
        ops: &ops,
        retrievals: &retrievals,
        sortie_archives: &sortie_archives,
        terrain: &terrain,
        world_packages: &world_packages,
        vworld: &host.vworld,
        identity: &identity,
    })
    .await?;
    let records_tasks = assembly::records::RecordsTasks::start(
        retrievals.clone(),
        &field.analyses,
        &registry,
        &agent,
        &ops,
    );
    let landing = records_tasks.auto.landing();
    let video = assembly::video::start(
        root,
        &config,
        assembly::platform::settings::Settings::new(store.clone()),
        registry.clone(),
        &accounts,
        ops.recorder.clone(),
    );
    let basemap = assembly::basemap::open(
        root,
        &var,
        host.vworld.clone(),
        assembly::platform::settings::Settings::new(store.clone()),
    )
    .await?;
    let inbox = Inbox::open(store.clone(), accounts.clone(), ops.recorder.clone()).await?;
    inbox.spawn_poller();
    let backups =
        Backups::open(BackupParts::product(store.clone(), &var, ops.guard.clone())).await?;
    backups.spawn_monitor();
    let exports = Exports::new(ExportParts::product(
        backups.clone(),
        models.clone(),
        ops.guard.clone(),
    ));
    let restores = Restores::new(RestoreParts::product(
        store.clone(),
        backups.clone(),
        &var,
        MIGRATIONS,
        ops.guard.clone(),
        LinksHeard::new(ops.manager.vehicle_links(), links_since),
        restart,
        &accounts,
    ));
    let upgrade_check = UpgradeChecker::new(UpgradeCheckParts {
        guard: ops.guard.clone(),
        links: LinksHeard::new(ops.manager.vehicle_links(), links_since),
        name_of: namer(&registry),
        listen: config.listen,
    });
    let quit_check = QuitChecker::new(QuitCheckParts {
        guard: ops.guard.clone(),
        links: LinksHeard::new(ops.manager.vehicle_links(), links_since),
        name_of: namer(&registry),
    });
    let model_files = ModelFiles::new(ModelFilesParts::product(models.clone()));
    let retention = Retention::open(RetentionParts {
        backup: backups.facts_port(),
        ..RetentionParts::product(store.clone(), &var, ops.recorder.clone())
    })
    .await?;
    retention.spawn_monitor();
    let web_dir = root.join(&config.web_dir);
    if !web_dir.join("index.html").is_file() {
        tracing::warn!(web_dir = %web_dir.display(), "no index.html, /gcs/ answers 404");
    }
    let (router, _) = assembly::assemble(
        store.clone(),
        &Domains {
            accounts: &accounts,
            assistant: &assistant,
            catalog: &catalog,
            models: &models,
            transfer: &transfer,
            profiles: &profiles,
            configs: &configs,
            runs: &runs,
            signings: &signings,
            work_profiles: &work_profiles,
            deploy: &deploy,
            ai_rollouts: &ai_rollouts,
            software: &software,
            ai_control: &ai_control,
            registry: &registry,
            agent: &agent,
            discovery: &discovery,
            ops: &ops,
            studio_link: &link,
            identity: &identity,
            health: &health,
            retention: &retention,
            backups: &backups,
            exports: &exports,
            restores: &restores,
            upgrade_check: &upgrade_check,
            quit_check: &quit_check,
            model_files: &model_files,
            host: &host,
            first_run: &first_run,
            terrain: &terrain,
            world_packages: &world_packages,
            retrievals: &retrievals,
            landing: &landing,
            deletions: &records_tasks.deletions,
            archive_checks: &records_tasks.checks,
            sortie_cache: &filler.handle(),
            sortie_archives: &sortie_archives,
            video: &video,
            basemap: &basemap,
            inbox: &inbox,
            derived_cache: &sortie_cache,
            judgments: &judgments,
            capability_facts: &capability_facts,
            field: &field,
        },
        &web_dir,
        AllowedHosts::new(&config.hostnames),
    );
    let first_admin_needed = accounts
        .first_admin_needed()
        .await
        .map_err(|error| format!("could not read whether an admin exists: {error:?}"))?;
    if first_admin_needed && install_token::ensure(&install_token)? {
        tracing::info!(path = %install_token.display(), "install token written");
    }

    let addr = SocketAddr::new(config.listen, config.http_port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(addr = %listener.local_addr()?, "serving");
    let (listener, listener_lost) = WatchedListener::new(listener, listener::MAX_CONNECTIONS);
    let (stop, stopped) = watch::channel(false);
    tokio::spawn({
        let models = models.clone();
        let stopped = until_stopped(stopped.clone());
        async move {
            stopped.await;
            models.shutdown();
        }
    });
    let closing = store.clone();
    let sim_host = SimHost::new(SimHostParts {
        registry: registry.clone(),
        manager: ops.manager.clone(),
        fleet: ops.fleet.clone(),
        vehicles: Arc::clone(&ops.vehicles),
        pairing: Arc::new(AgentPairing(agent.clone())),
        media: SimMedia {
            relay: Arc::new(video.relay()),
            ..SimMedia::unbuilt()
        },
        reserved_udp: reserved_udp(&config),
    });
    let link_task = serve_studio_link(
        &config,
        &link,
        assembly::studio_link_router(store, &accounts, &link, &sim_host),
        stopped.clone(),
    )
    .await;
    let http = listener::serve(listener, router, until_stopped(stopped));
    let guard = ops.guard.clone();
    let restart_seen = restart_requested.clone();
    let supervisor = async move {
        let mut restart_requested = restart_requested;
        let signal = async move {
            tokio::select! {
                () = shutdown => {}
                _ = restart_requested.wait_for(|requested| *requested) => {}
            }
        };
        let reason = listener::supervise(
            signal,
            listener_lost,
            &guard,
            &links,
            &listener_state,
            listener::HOLD_RECHECK,
        )
        .await;
        let _ = stop.send(true);
        reason
    };
    let ((), reason) = tokio::join!(http, supervisor);
    if let Some(task) = link_task {
        let _ = task.await;
    }
    transfer_task.abort();
    exports.stop().await;
    restores.stop().await;
    model_files.stop().await;
    backups.stop().await;
    retention.stop().await;
    ops.recorder.flush().await;
    field.analyses.stop().await;
    field.in_flight.stop().await;
    records_tasks.stop().await;
    judgments.stop().await;
    filler.stop().await;
    if let Err(error) = sortie_cache.close().await {
        tracing::error!(%error, "sortie cache not closed cleanly");
    }
    if let Err(error) = ops.manager.save_signing_timestamps().await {
        tracing::error!(?error, "signing timestamps not saved");
    }
    if let Err(error) = basemap.close().await {
        tracing::error!(%error, "basemap.mbtiles not closed cleanly");
    }
    if let Err(error) = closing.close().await {
        tracing::error!(%error, "gcs.db not closed cleanly");
    }
    match reason {
        Stop::Signal if *restart_seen.borrow() => {
            tracing::info!("stopped to restart");
            Ok(Stopped::ForRestart)
        }
        Stop::Signal => {
            tracing::info!("stopped");
            Ok(Stopped::Done)
        }
        // A failure exit, so the service starts the GCS again.
        Stop::ListenerLost => Err("main API listener lost".into()),
    }
}

/// Signing keys reach the links, and a vehicle with no companion its key over its route.
async fn vehicle_signings(
    store: &Store,
    profiles: &Profiles,
    configs: &VehicleConfigs,
    ops: &Ops,
) -> Result<fleet_config::VehicleSignings, fleet_config::RunError> {
    fleet_config::VehicleSignings::open(
        store.clone(),
        profiles.clone(),
        configs.clone(),
        Arc::new(ManagerSigning(ops.manager.clone())),
        fleet_config::SigningTiming::default(),
    )
    .await
}

/// Config pushes reach each vehicle's paired companion through the registry and the agent client,
/// and appendix B reads the live fleet.
async fn vehicle_configs(
    store: &Store,
    profiles: &Profiles,
    registry: &Registry,
    agent: &FleetAgent,
    identity: &GcsIdentity,
    ops: &Ops,
) -> Result<VehicleConfigs, fleet_config::ConfigPushError> {
    let companions = ConfigCompanions {
        registry: registry.clone(),
        agent: agent.clone(),
        gcs_id: identity.gcs_id().to_owned(),
    };
    VehicleConfigs::open(
        store.clone(),
        profiles.clone(),
        Arc::new(companions),
        ops.guard.clone(),
        fleet_config::Timing::default(),
    )
    .await
}

async fn until_stopped(mut stopped: watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stopped| *stopped).await;
}

/// Starts the studio-link listener and, unless it listens on loopback only,
/// its mDNS advert. A port that cannot be bound leaves the GCS serving
/// operators without Studio pairing.
async fn serve_studio_link(
    config: &GcsConfig,
    link: &StudioLink,
    router: axum::Router,
    stopped: watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    let addr = SocketAddr::new(config.studio_link_listen, config.studio_link_port);
    let listener = match link.bind(addr).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!(%addr, %error, "studio-link listener not started; Studio cannot pair");
            return None;
        }
    };
    tracing::info!(addr = %listener.bound_to(), fingerprint = %link.fingerprint().hex(), "studio link serving");
    // A loopback listener has no one on the network to tell.
    let mdns = if addr.ip().is_loopback() {
        None
    } else {
        link.advertise(listener.bound_to().port())
    };
    Some(tokio::spawn(async move {
        if let Err(error) = studio_link::serve(router, listener, until_stopped(stopped)).await {
            tracing::error!(%error, "studio-link listener stopped");
        }
        if let Some(mdns) = mdns {
            let _ = mdns.shutdown();
        }
    }))
}

fn reset_password(root: &Path, username: &str) -> Result<(), Error> {
    if let Some(restore_id) = restore::pending_restore_id(&root.join("var"))? {
        return Err(format!(
            "restore {restore_id} is pending: the next start replaces var/gcs.db, so a password \
             set now would be lost. Start the GCS to apply the restore, then reset the password."
        )
        .into());
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
    let temporary = accounts::reset_password_locally(&root.join("var/gcs.db"), username)?;
    println!("temporary password for {username}: {temporary}");
    println!("It must be changed at next login. The account's sessions end within 30 s.");
    Ok(())
}

/// The deploy engine's job kinds besides the work profile kind.
fn deploy_kinds(
    ai_deploy: &assembly::ai_deploy::AiDeploy,
    software: &assembly::software::SoftwareDeploy,
    agent: &FleetAgent,
) -> Vec<Arc<dyn fleet_deploy::JobKindSpec>> {
    let mut kinds = ai_deploy.kinds(agent.clone());
    kinds.push(software.kind(agent.clone()));
    kinds
}

/// The transfer listener binds the HTTP listen address. Real vehicles are
/// told that address, or with a wildcard listen the first hostname that is
/// an IP address. A loopback listen tells them nothing: no vehicle reaches
/// it. Port 0 turns the listener off.
fn transfer_config(config: &GcsConfig) -> fleet_deploy::TransferConfig {
    if config.transfer_port == 0 {
        return fleet_deploy::TransferConfig {
            binds: Vec::new(),
            advertised: None,
        };
    }
    let advertised = if config.listen.is_unspecified() {
        config
            .hostnames
            .iter()
            .filter_map(|name| name.parse::<std::net::IpAddr>().ok())
            .find(|ip| !ip.is_loopback())
    } else {
        Some(config.listen).filter(|ip| !ip.is_loopback())
    };
    fleet_deploy::TransferConfig {
        binds: vec![SocketAddr::new(config.listen, config.transfer_port)],
        advertised,
    }
}

/// The ports the system check watches. A port bound to loopback needs no firewall rule.
fn watched_ports(config: &GcsConfig) -> Vec<WatchedPort> {
    let single = |role, protocol, port, inbound| WatchedPort {
        role,
        protocol,
        first: port,
        last: port,
        inbound,
    };
    vec![
        single(
            PortRole::Http,
            Protocol::Tcp,
            config.http_port,
            !config.listen.is_loopback(),
        ),
        single(
            PortRole::StudioLink,
            Protocol::Tcp,
            config.studio_link_port,
            !config.studio_link_listen.is_loopback(),
        ),
        single(PortRole::Beacon, Protocol::Udp, config.beacon_port, true),
        WatchedPort {
            role: PortRole::Mavlink,
            protocol: Protocol::Udp,
            first: config.mavlink_ports.first(),
            last: config.mavlink_ports.last(),
            inbound: true,
        },
    ]
}

/// UDP ports this GCS binds itself, which no sim slot may take.
fn reserved_udp(config: &GcsConfig) -> Vec<config::PortRange> {
    vec![
        config.mavlink_ports,
        config::PortRange::single(config.beacon_port),
    ]
}

/// Link confirmations name vehicles as the registry does.
fn namer(registry: &Registry) -> ops_link::VehicleNamer {
    let registry = registry.clone();
    std::sync::Arc::new(move |sysid| registry.name_of(sysid))
}

/// Builds the same router `serve` does, on a throwaway store, and prints
/// its document. `cargo xtask gen` reads it.
fn print_error_situations() {
    let mut lines: Vec<String> = assembly::error_situations()
        .into_iter()
        .flat_map(|claims| {
            claims
                .situations
                .iter()
                .map(move |situation| format!("{}\t{situation}", claims.type_name))
        })
        .collect();
    lines.sort_unstable();
    for line in lines {
        println!("{line}");
    }
}

async fn print_openapi() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(&dir.path().join("gcs.db"))?;
    let accounts = Accounts::new(
        store.clone(),
        accounts::Config {
            install_token: dir.path().join("install-token"),
            secure_cookie: false,
            resync_every: accounts::RESYNC_EVERY,
        },
    );
    let catalog = Catalog::new(store.clone());
    store.migrate(MIGRATIONS).await?;
    // The sweep at open reads the models table, so it opens after the migrations.
    let models = FleetModels::open(
        store.clone(),
        fleet_models::Config {
            artifacts: dir.path().join("model-artifacts"),
            max_upload_bytes: fleet_models::DEFAULT_MAX_UPLOAD_BYTES,
        },
        assembly::models::unavailable_ports(),
    )
    .await?;
    let registry = Registry::open(store.clone()).await?;
    let secrets = simi_secrets::Secrets::open(dir.path().join("gcs-secrets.json"))?;
    let profiles = Profiles::open(store.clone(), secrets.clone()).await?;
    let ops = Ops::start(
        store.clone(),
        GcsConfig::default().mavlink_ports,
        namer(&registry),
        SigningStart::default(),
        None,
    )
    .await?;
    let agent = FleetAgent::open(
        &dir.path().join("gcs-identity.key"),
        Arc::new(RegistryAgents(registry.clone())),
    )?;
    let discovery = Arc::new(Discovery::default());
    let (identity, _) = GcsIdentity::load_or_create(&dir.path().join("gcs-identity.key"))?;
    let identity = Arc::new(identity);
    let configs = vehicle_configs(&store, &profiles, &registry, &agent, &identity, &ops).await?;
    let signings = vehicle_signings(&store, &profiles, &configs, &ops).await?;
    let runs = fleet_config::Runs::open(
        store.clone(),
        configs.clone(),
        profiles.clone(),
        signings.clone(),
        Arc::new(AgentProvisioners {
            registry: registry.clone(),
            agent: agent.clone(),
        }),
        fleet_config::ProvisioningTiming::default(),
    )
    .await?;
    let assistant = assembly::assistant::assistant(
        store.clone(),
        secrets.clone(),
        assembly::assistant::mcp_target(&GcsConfig::default()),
    );
    let host = Host::new(
        store.clone(),
        dir.path(),
        watched_ports(&GcsConfig::default()),
        secrets,
    );
    let first_run = FirstRun::new(
        accounts.clone(),
        &host,
        &ops,
        dir.path(),
        NetworkBinding::of(&GcsConfig::default()),
        RestartRequest::new().0,
    );
    let terrain = assembly::terrain::terrain(
        dir.path(),
        assembly::terrain::Glo30Https::new(
            assembly::platform::settings::Settings::new(store.clone()),
            ops_mission::terrain::GLO30_BASE_URL,
        ),
    );
    let world_packages =
        assembly::terrain::world_packages(store.clone(), dir.path(), &terrain).await?;
    let transfer = fleet_deploy::Transfer::new(
        store.clone(),
        Arc::new(ops_api::SystemClock),
        fleet_deploy::TransferConfig {
            binds: Vec::new(),
            advertised: None,
        },
    );
    let ai_deploy =
        assembly::ai_deploy::AiDeploy::new(registry.clone(), models.clone(), None, dir.path());
    let software_deploy =
        assembly::software::SoftwareDeploy::new(registry.clone(), None, dir.path());
    let (work_profiles, deploy) = assembly::work_profile::open(
        store.clone(),
        configs.clone(),
        models.clone(),
        ops.guard.clone(),
        transfer.clone(),
        deploy_kinds(&ai_deploy, &software_deploy, &agent),
    )
    .await
    .map_err(|error| format!("deploy engine did not open: {error:?}"))?;
    let software = software_deploy
        .open(
            store.clone(),
            deploy.clone(),
            ops.guard.clone(),
            transfer.clone(),
        )
        .await?;
    let ai_rollouts = ai_deploy
        .rollouts(
            store.clone(),
            deploy.clone(),
            ops.guard.clone(),
            transfer.clone(),
        )
        .with_software(software.clone());
    let ai_control = ai_deploy.control(
        deploy.clone(),
        store.clone(),
        ops.guard.clone(),
        agent.clone(),
    );
    let video = assembly::video::start(
        dir.path(),
        &GcsConfig::default(),
        assembly::platform::settings::Settings::new(store.clone()),
        registry.clone(),
        &accounts,
        ops.recorder.clone(),
    );
    let basemap = assembly::basemap::open(
        dir.path(),
        dir.path(),
        host.vworld.clone(),
        assembly::platform::settings::Settings::new(store.clone()),
    )
    .await?;
    let retrievals =
        assembly::records::retrievals(&store, dir.path(), &registry, &agent, &ops, Arc::new(|| {}))
            .await?;
    let (sortie_cache, filler) =
        assembly::records::start_sortie_cache(&store, dir.path(), &registry, &ops).await?;
    let judgments = assembly::records::start_judgments(
        &store,
        dir.path(),
        &registry,
        &catalog,
        &ops,
        &sortie_cache,
        Arc::new(assembly::terrain::SortieGround {
            terrain: terrain.clone(),
            packages: world_packages.clone(),
        }),
    )
    .await?;
    let inbox = Inbox::open(store.clone(), accounts.clone(), ops.recorder.clone()).await?;
    let backups = Backups::open(BackupParts::product(
        store.clone(),
        dir.path(),
        ops.guard.clone(),
    ))
    .await?;
    let exports = Exports::new(ExportParts::product(
        backups.clone(),
        models.clone(),
        ops.guard.clone(),
    ));
    let restores = Restores::new(RestoreParts::product(
        store.clone(),
        backups.clone(),
        dir.path(),
        MIGRATIONS,
        ops.guard.clone(),
        LinksHeard::new(ops.manager.vehicle_links(), tokio::time::Instant::now()),
        RestartRequest::new().0,
        &accounts,
    ));
    let upgrade_check = UpgradeChecker::new(UpgradeCheckParts {
        guard: ops.guard.clone(),
        links: LinksHeard::new(ops.manager.vehicle_links(), tokio::time::Instant::now()),
        name_of: namer(&registry),
        listen: std::net::Ipv4Addr::LOCALHOST.into(),
    });
    let quit_check = QuitChecker::new(QuitCheckParts {
        guard: ops.guard.clone(),
        links: LinksHeard::new(ops.manager.vehicle_links(), tokio::time::Instant::now()),
        name_of: namer(&registry),
    });
    let model_files = ModelFiles::new(ModelFilesParts::product(models.clone()));
    let retention = Retention::open(RetentionParts {
        backup: backups.facts_port(),
        ..RetentionParts::product(store.clone(), dir.path(), ops.recorder.clone())
    })
    .await?;
    let sortie_archives =
        assembly::records::sortie_archives(&store, &retrievals, dir.path(), &registry, &catalog)
            .await?;
    let field = assembly::field_analysis::open(assembly::field_analysis::FieldParts {
        store: &store,
        root: dir.path(),
        var: dir.path(),
        registry: &registry,
        ops: &ops,
        retrievals: &retrievals,
        sortie_archives: &sortie_archives,
        terrain: &terrain,
        world_packages: &world_packages,
        vworld: &host.vworld,
        identity: &identity,
    })
    .await?;
    let (router, openapi) = assembly::assemble(
        store.clone(),
        &Domains {
            accounts: &accounts,
            assistant: &assistant,
            catalog: &catalog,
            models: &models,
            transfer: &transfer,
            profiles: &profiles,
            configs: &configs,
            runs: &runs,
            signings: &signings,
            work_profiles: &work_profiles,
            deploy: &deploy,
            ai_rollouts: &ai_rollouts,
            software: &software,
            ai_control: &ai_control,
            registry: &registry,
            agent: &agent,
            discovery: &discovery,
            ops: &ops,
            studio_link: &StudioLink::new(&identity, accounts.clone()),
            identity: &identity,
            health: &Health::new(
                store.clone(),
                &ops,
                watch::channel(ListenerState::Serving).1,
                Arc::new(accounts.clone()),
                None,
            ),
            retention: &retention,
            backups: &backups,
            exports: &exports,
            restores: &restores,
            upgrade_check: &upgrade_check,
            quit_check: &quit_check,
            model_files: &model_files,
            host: &host,
            first_run: &first_run,
            terrain: &terrain,
            world_packages: &world_packages,
            retrievals: &retrievals,
            landing: &watch::channel(ops_records::auto::LandingBook::new()).1,
            deletions: &assembly::records::deletions(&retrievals, Some(&field.analyses)),
            archive_checks: &assembly::records::archive_checks(&retrievals, &registry, &ops),
            sortie_cache: &filler.handle(),
            sortie_archives: &sortie_archives,
            video: &video,
            basemap: &basemap,
            inbox: &inbox,
            derived_cache: &sortie_cache,
            judgments: &judgments,
            capability_facts: &assembly::models::registry_facts(registry.clone(), agent.clone()),
            field: &field,
        },
        dir.path(),
        AllowedHosts::new(&[]),
    );
    drop(router);
    field.analyses.stop().await;
    field.in_flight.stop().await;
    backups.stop().await;
    retention.stop().await;
    judgments.stop().await;
    filler.stop().await;
    sortie_cache.close().await?;
    basemap.close().await?;
    store.close().await?;
    println!("{}", openapi.to_pretty_json()?);
    Ok(())
}
