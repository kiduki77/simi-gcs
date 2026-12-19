//! Implementer-owned rows of G8-02: how a download ends when its client stalls, leaves or the
//! server stops, and that a request never shows its password.

use std::io::Write as _;

use super::*;

/// A sink over a channel that already holds one unread chunk.
fn full_sink(stall: Duration) -> (ChannelSink, mpsc::Receiver<Chunk>, watch::Sender<bool>) {
    let (sender, receiver) = mpsc::channel::<Chunk>(1);
    sender.try_send(Ok(Bytes::from_static(b"unread"))).unwrap();
    let stop = watch::channel(false).0;
    let sink = ChannelSink {
        sender,
        runtime: tokio::runtime::Handle::current(),
        stop: stop.subscribe(),
        stall,
    };
    (sink, receiver, stop)
}

async fn ended_by(mut sink: ChannelSink) -> Ended {
    let error = tokio::task::spawn_blocking(move || sink.write(b"next").unwrap_err())
        .await
        .unwrap();
    Ended::of(&Halt::Write(error))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_takes_nothing_is_cut_as_stalled() {
    let (sink, _receiver, _stop) = full_sink(Duration::ZERO);
    assert_eq!(ended_by(sink).await, Ended::CutStalled);
    assert_eq!(Ended::CutStalled.word(), "cut_stalled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_leaves_ends_the_download_cancelled() {
    let (sink, receiver, _stop) = full_sink(STALL_LIMIT);
    drop(receiver);
    assert_eq!(ended_by(sink).await, Ended::Cancelled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_ends_the_download_stopped() {
    let (sink, _receiver, stop) = full_sink(STALL_LIMIT);
    stop.send_replace(true);
    assert_eq!(ended_by(sink).await, Ended::Stopped);
}

#[test]
fn only_a_completed_download_is_accepted() {
    assert!(Ended::Completed.status().is_success());
    for cut in [
        Ended::CutBlocked,
        Ended::CutCorrupt,
        Ended::CutStalled,
        Ended::Cancelled,
        Ended::Stopped,
    ] {
        let status = cut.status();
        assert!(
            status.is_client_error() || status.is_server_error(),
            "{cut}: {status}"
        );
    }
}

#[test]
fn a_request_never_shows_its_password() {
    let request: ExportBackup = serde_json::from_value(json!({
        "password": "correct horse battery staple",
        "destination": "download",
    }))
    .unwrap();
    assert!(!format!("{request:?}").contains("horse"), "{request:?}");
    assert_eq!(request.password.as_str(), "correct horse battery staple");
}

#[test]
fn password_bounds_count_characters() {
    assert!(password_bounds(&"가".repeat(10), PASSWORD_MIN_CHARS).is_ok());
    assert!(matches!(
        password_bounds(&"x".repeat(9), PASSWORD_MIN_CHARS),
        Err(Bounds::TooShort)
    ));
    assert!(password_bounds(&"x".repeat(1024), PASSWORD_MIN_CHARS).is_ok());
    assert!(matches!(
        password_bounds(&"x".repeat(1025), PASSWORD_MIN_CHARS),
        Err(Bounds::TooLong)
    ));
    assert!(matches!(password_bounds("", 1), Err(Bounds::TooShort)));
}
