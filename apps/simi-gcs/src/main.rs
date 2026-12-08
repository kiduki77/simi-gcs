mod assembly;
mod config;
mod install_token;
mod logging;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use accounts::Accounts;
use catalog::Catalog;
use fleet_agent::FleetAgent;
use fleet_agent::discovery::Discovery;
use fleet_models::FleetModels;
use fleet_registry::Registry;
use simi_store::Store;

use crate::assembly::fleet::RegistryAgents;
use crate::assembly::ops::Ops;
use crate::assembly::{AllowedHosts, Domains};
use crate::config::GcsConfig;

const USAGE: &str = "usage: simi-gcs serve [--root <dir>]
       simi-gcs reset-password <username> [--root <dir>]
       simi-gcs openapi

serve           Serves the GCS. <dir> (default: the current directory) holds
                var/gcs-config.json, var/gcs.db, var/gcs-identity.key,
                var/install-token, and logs/.
reset-password  Gives <username> a temporary password, printed once, to be
                changed at next login. Ends their sessions, within 30 s when
                the server is running. Run it at the server's console.
openapi         Prints the OpenAPI document of every route and exits.";

type Error = Box<dyn std::error::Error>;

enum Command {
    Serve { root: PathBuf },
    ResetPassword { username: String, root: PathBuf },
    OpenApi,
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
        _ => None,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match parse(&args) {
        Some(Command::Serve { root }) => serve(&root).await,
        Some(Command::ResetPassword { username, root }) => reset_password(&root, &username),
        Some(Command::OpenApi) => print_openapi().await,
        None => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "simi-gcs stopped");
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn serve(root: &Path) -> Result<(), Error> {
    let var = root.join("var");
    std::fs::create_dir_all(&var)?;
    let _log_writer = logging::init(&root.join("logs"))?;
    let config = GcsConfig::load(&var.join("gcs-config.json"))?;

    let store = Store::open(&var.join("gcs.db"))?;
    store
        .migrate(&[
            simi_http::MIGRATIONS,
            accounts::MIGRATIONS,
            catalog::MIGRATIONS,
            fleet_models::MIGRATIONS,
            fleet_registry::MIGRATIONS,
            ops_link::MIGRATIONS,
            ops_records::MIGRATIONS,
            assembly::platform::settings::MIGRATIONS,
        ])
        .await?;
    let catalog = Catalog::new(store.clone());
    catalog.seed_shipped().await?;
    let registry = Registry::open(store.clone()).await?;
    let ops = Ops::start(store.clone(), config.mavlink_ports, namer(&registry)).await?;
    let models = FleetModels::open(
        store.clone(),
        fleet_models::Config {
            artifacts: var.join("model-artifacts"),
            max_upload_bytes: config.model_upload_max_bytes,
        },
    )
    .await?;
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
    let web_dir = root.join(&config.web_dir);
    if !web_dir.join("index.html").is_file() {
        tracing::warn!(web_dir = %web_dir.display(), "no index.html, /gcs/ answers 404");
    }
    let (router, _) = assembly::assemble(
        store,
        &Domains {
            accounts: &accounts,
            catalog: &catalog,
            models: &models,
            registry: &registry,
            agent: &agent,
            discovery: &discovery,
            ops: &ops,
        },
        &web_dir,
        AllowedHosts::new(&config.hostnames),
    );
    if assembly::first_admin_needed(&router).await? && install_token::ensure(&install_token)? {
        tracing::info!(path = %install_token.display(), "install token written");
    }

    let addr = SocketAddr::new(config.listen, config.http_port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(addr = %listener.local_addr()?, "serving");
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    ops.recorder.flush().await;
    tracing::info!("stopped");
    Ok(())
}

fn reset_password(root: &Path, username: &str) -> Result<(), Error> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
    let temporary = accounts::reset_password_locally(&root.join("var/gcs.db"), username)?;
    println!("temporary password for {username}: {temporary}");
    println!("It must be changed at next login. The account's sessions end within 30 s.");
    Ok(())
}

/// Link confirmations name vehicles as the registry does.
fn namer(registry: &Registry) -> ops_link::VehicleNamer {
    let registry = registry.clone();
    std::sync::Arc::new(move |sysid| registry.name_of(sysid))
}

/// Builds the same router `serve` does, on a throwaway store, and prints
/// its document. `cargo xtask gen` reads it.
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
    let models = FleetModels::open(
        store.clone(),
        fleet_models::Config {
            artifacts: dir.path().join("model-artifacts"),
            max_upload_bytes: fleet_models::DEFAULT_MAX_UPLOAD_BYTES,
        },
    )
    .await?;
    store
        .migrate(&[
            fleet_registry::MIGRATIONS,
            ops_link::MIGRATIONS,
            ops_records::MIGRATIONS,
        ])
        .await?;
    let registry = Registry::open(store.clone()).await?;
    let ops = Ops::start(
        store.clone(),
        GcsConfig::default().mavlink_ports,
        namer(&registry),
    )
    .await?;
    let agent = FleetAgent::open(
        &dir.path().join("gcs-identity.key"),
        Arc::new(RegistryAgents(registry.clone())),
    )?;
    let discovery = Arc::new(Discovery::default());
    let (router, openapi) = assembly::assemble(
        store.clone(),
        &Domains {
            accounts: &accounts,
            catalog: &catalog,
            models: &models,
            registry: &registry,
            agent: &agent,
            discovery: &discovery,
            ops: &ops,
        },
        dir.path(),
        AllowedHosts::new(&[]),
    );
    drop(router);
    store.close().await?;
    println!("{}", openapi.to_pretty_json()?);
    Ok(())
}
