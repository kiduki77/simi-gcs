//! A store move whose client leaves before the 202 is written still runs to its end
//! (G5-23 E1, E12, I6).

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, header};
use fleet_models::Seams;
use fleet_models::seams::FsEvent;
use serde_json::{Value, json};
use support::g523::{Blocker, fs_seam, server_with};
use support::{ADMIN, Server, request};
use tempfile::TempDir;
use tower::ServiceExt as _;

const MOVE_AUDIT: &str = "fleet.ai_settings.model_store";
/// Only stops a broken build from hanging; a working move ends long before it.
const HANG_GUARD: Duration = Duration::from_secs(60);

fn text(path: &Path) -> String {
    path.to_str().expect("a UTF-8 test path").to_owned()
}

async fn move_end(server: &Server) -> Value {
    loop {
        let view = server.ai_settings().await["model_store"].clone();
        match view["move"]["state"].as_str() {
            Some("copying") => {}
            Some("done" | "failed") => return view["move"].clone(),
            _ => panic!("the view shows no move: {view}"),
        }
        tokio::task::yield_now().await;
    }
}

async fn settled_audit(server: &Server) -> Vec<(String, Value)> {
    loop {
        let audit = server.audit(MOVE_AUDIT).await;
        if !audit.is_empty() && audit.iter().all(|(result, _)| result != "result_unknown") {
            return audit;
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_whose_client_left_before_the_answer_still_runs_to_its_end() {
    let volume = TempDir::new().unwrap();
    let target = volume.path().join("store");
    let armed = Arc::new(AtomicBool::new(false));
    let blocker = Blocker::new();
    let seam = {
        let armed = Arc::clone(&armed);
        let blocker = Arc::clone(&blocker);
        let volume = volume.path().to_path_buf();
        fs_seam(move |event| {
            if let FsEvent::FreeSpace { path, .. } = event
                && armed.load(Ordering::SeqCst)
                && !path.starts_with(&volume)
            {
                blocker.block();
            }
            Ok(())
        })
    };
    let server = server_with(Seams {
        point: None,
        fs: Some(seam),
    })
    .await;
    server.onnx(1).await;

    armed.store(true, Ordering::SeqCst);
    let put = request(Method::PUT, "/ai-settings/model-store", ADMIN)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "path": text(&target) }).to_string()))
        .unwrap();
    let router = server.router.clone();
    let client = tokio::spawn(async move { router.oneshot(put).await });
    while blocker.entered() == 0 {
        tokio::task::yield_now().await;
    }
    client.abort();
    assert!(
        client.await.unwrap_err().is_cancelled(),
        "the client left while the 202 view read free space"
    );
    blocker.release();

    let ended = tokio::time::timeout(HANG_GUARD, move_end(&server))
        .await
        .expect("the move whose client left never ended");
    assert_eq!(ended["state"], "done", "{ended}");
    let view = server.ai_settings().await["model_store"].clone();
    assert_eq!(view["path"], text(&target), "{view}");

    let audit = tokio::time::timeout(HANG_GUARD, settled_audit(&server))
        .await
        .expect("the move's audit row stayed result_unknown");
    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(audit[0].0, "accepted", "{}", audit[0].1);
    assert_eq!(audit[0].1["to"], text(&target), "{}", audit[0].1);
}
