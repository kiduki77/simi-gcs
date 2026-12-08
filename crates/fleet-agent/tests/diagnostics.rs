mod support;

use std::io;
use std::sync::{Arc, Mutex};

use fleet_agent::AgentClient;
use fleet_agent::diagnostics::{HealthReading, ReadFailure, read_diagnostics};
use serde_json::json;
use support::{Keys, Reply, serve};

const DRONE: u8 = 1;
const GCS: u8 = 3;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A paired device signs whatever it likes. Its text never reaches the log as written.
#[tokio::test]
async fn a_signed_document_cannot_write_into_the_log() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let key = keys.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    let hostile = "ok\n2026-12-08 ERROR forged line \u{1b}[2J";
    let agent = serve(keys.tls(), move |request| {
        Reply::json(200, &json!({"status": hostile, "agent_version": hostile}))
            .signed(&key, &device_id, request)
    })
    .await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));

    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .finish();
    let diagnostics = {
        let _default = tracing::subscriber::set_default(subscriber);
        read_diagnostics(&client).await
    };

    assert_eq!(
        diagnostics.health,
        HealthReading::Unavailable {
            reason: ReadFailure::Unreadable
        }
    );
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("agent document unreadable"), "{log}");
    assert!(!log.contains('\u{1b}'), "{log:?}");
    assert!(!log.contains("forged"), "{log:?}");
    for line in log.lines() {
        assert!(line.trim_start().starts_with("WARN"), "{log:?}");
    }
}
