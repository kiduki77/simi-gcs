//! Serves `/api/auth/v1` alone, for trying login with curl before the
//! `simi-gcs` binary exists (G2-04).
//!
//! ```sh
//! cargo run -p accounts --example serve -- <data dir> [127.0.0.1:8000]
//! ```
//!
//! Writes `<data dir>/install-token` when there is none and prints it.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use accounts::{Accounts, Config};
use simi_http::{Api, ApiContext};
use simi_store::Store;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("usage: serve <data dir> [addr]"));
    let addr: SocketAddr = args
        .next()
        .unwrap_or_else(|| "127.0.0.1:8000".to_owned())
        .parse()
        .expect("addr is host:port");
    std::fs::create_dir_all(&dir).unwrap();

    let install_token = dir.join("install-token");
    if !install_token.exists() {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).unwrap();
        std::fs::write(&install_token, hex::encode(bytes)).unwrap();
    }
    if let Ok(token) = std::fs::read_to_string(&install_token) {
        println!("install token: {}", token.trim());
    }

    let store = Store::open(&dir.join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, accounts::MIGRATIONS])
        .await
        .unwrap();
    let accounts = Accounts::new(
        store.clone(),
        Config {
            install_token,
            secure_cookie: false,
            resync_every: accounts::RESYNC_EVERY,
        },
    );
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(accounts.clone())))
        .nest("/api/auth/v1", accounts.routes())
        .into_parts();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    println!("listening on http://{addr}/api/auth/v1");
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .unwrap();
}
