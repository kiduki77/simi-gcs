mod assembly;
mod config;
mod install_token;
mod logging;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use accounts::Accounts;
use catalog::Catalog;
use simi_store::Store;

use crate::assembly::AllowedHosts;
use crate::config::GcsConfig;

const USAGE: &str = "usage: simi-gcs serve [--root <dir>]
       simi-gcs openapi
       simi-gcs inspect-model <path>

serve    Serves the GCS. <dir> (default: the current directory) holds
         var/gcs-config.json, var/gcs.db, var/install-token, and logs/.
openapi  Prints the OpenAPI document of every route and exits.
inspect-model
         Inspects one ONNX file and prints JSON. The server runs it as a
         sandboxed child; it waits for the go line on stdin.";

type Error = Box<dyn std::error::Error>;

enum Command {
    Serve { root: PathBuf },
    OpenApi,
    InspectModel { path: PathBuf },
}

fn parse(args: &[String]) -> Option<Command> {
    match args {
        [command] if command == "serve" => Some(Command::Serve {
            root: PathBuf::from("."),
        }),
        [command, flag, root] if command == "serve" && flag == "--root" => Some(Command::Serve {
            root: PathBuf::from(root),
        }),
        [command] if command == "openapi" => Some(Command::OpenApi),
        [command, path] if command == fleet_models::INSPECT_SUBCOMMAND => {
            Some(Command::InspectModel {
                path: PathBuf::from(path),
            })
        }
        _ => None,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse(&args) {
        // Before any runtime or thread starts: the child stays small under
        // its memory cap.
        Some(Command::InspectModel { path }) => return fleet_models::child_main(&path),
        Some(command) => command,
        None => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(async {
        match command {
            Command::Serve { root } => serve(&root).await,
            Command::OpenApi => print_openapi().await,
            Command::InspectModel { .. } => unreachable!("handled before the runtime"),
        }
    });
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
        ])
        .await?;
    let catalog = Catalog::new(store.clone());
    catalog.seed_shipped().await?;
    let models = open_models(store.clone(), &var).await?;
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
        &accounts,
        &catalog,
        &models,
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
    tracing::info!("stopped");
    Ok(())
}

/// The model registry over `var/model-artifacts/`, inspecting models in
/// sandboxed children of this executable. Trusted signing keys arrive with
/// G5-23; until then every signature reads as an unknown key.
async fn open_models(store: Store, var: &Path) -> Result<fleet_models::FleetModels, Error> {
    let config = fleet_models::Config {
        artifacts: var.join("model-artifacts"),
        inspector: fleet_models::SandboxInspector::new(std::env::current_exe()?),
        trusted: simi_wire::release::TrustedKeys::default(),
        limits: fleet_models::UploadLimits::default(),
    };
    Ok(fleet_models::FleetModels::open(store, config).await?)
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
    store.migrate(&[fleet_models::MIGRATIONS]).await?;
    let models = open_models(store.clone(), dir.path()).await?;
    let (router, openapi) = assembly::assemble(
        store.clone(),
        &accounts,
        &catalog,
        &models,
        dir.path(),
        AllowedHosts::new(&[]),
    );
    drop(router);
    store.close().await?;
    println!("{}", openapi.to_pretty_json()?);
    Ok(())
}
