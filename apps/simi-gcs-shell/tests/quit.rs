//! G8-05 frozen acceptance tests, shell side: design rows H1 to H6, H8 and H9. The probe runs
//! against fake servers on loopback, and the lifecycle is stepped by hand. The fixtures are the
//! ones the server's tests compare its answers with. No assertion depends on how fast the machine
//! is: a fake server holds its socket until the test lets it go, with a backstop so a probe that
//! never gives up cannot hang the run.

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use simi_gcs_shell::lifecycle::{Effect, Event, Shell};
use simi_gcs_shell::quit::{
    NoAnswer, OneAnswer, QUIT_CHECK_PATH, QUIT_PROBE_DEADLINE, QuitAnswer, QuitBlocker,
    QuitDecision, QuitProbe, QuitReason, check_quit, decide_quit, probe_finished,
};

/// How long a fake server waits for the test at most. Not a bound on the probe: a probe that
/// passes waits on nothing near it.
const BACKSTOP: Duration = Duration::from_secs(10);
/// The short deadline the hanging-server cases give the probe.
const SHORT: Duration = Duration::from_millis(100);
const DRIP_EVERY: Duration = Duration::from_millis(40);
const CAP_BYTES: usize = 256 * 1024;
const NOTHING: [Effect; 0] = [];

fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/quit-check")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn ok_json(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

enum Reply {
    /// Writes these bytes, then closes its side.
    Bytes(Vec<u8>),
    /// Accepts, reads the request and never answers.
    Silent,
    /// Writes this head, then one body byte every [`DRIP_EVERY`] without end.
    Drip(Vec<u8>),
}

/// One connection served on loopback. Dropping it lets the server thread go.
struct Fake {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    _release: mpsc::Sender<()>,
}

impl Fake {
    fn serve(reply: Reply) -> Fake {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (release, released) = mpsc::channel::<()>();
        let seen = Arc::clone(&requests);
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(BACKSTOP));
            seen.lock().unwrap().push(read_head(&mut stream));
            match reply {
                Reply::Bytes(bytes) => {
                    let _ = stream.write_all(&bytes);
                    let _ = stream.shutdown(Shutdown::Write);
                    drain(&mut stream);
                }
                Reply::Silent => {
                    let _ = released.recv_timeout(BACKSTOP);
                }
                Reply::Drip(head) => {
                    if stream.write_all(&head).is_err() {
                        return;
                    }
                    for _ in 0..BACKSTOP.as_millis() / DRIP_EVERY.as_millis() {
                        if released.recv_timeout(DRIP_EVERY) != Err(RecvTimeoutError::Timeout) {
                            return;
                        }
                        if stream.write_all(b" ").is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Fake {
            port,
            requests,
            _release: release,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

/// The request up to the end of its head.
fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// Reads until the probe closes, so the reply is never cut by a reset.
fn drain(stream: &mut TcpStream) {
    let mut sink = [0u8; 1024];
    loop {
        match stream.read(&mut sink) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn probe(reply: Reply, deadline: Duration) -> QuitProbe {
    let fake = Fake::serve(reply);
    check_quit(fake.port, Instant::now() + deadline)
}

fn probe_json(body: &str) -> QuitProbe {
    probe(Reply::Bytes(ok_json(body)), QUIT_PROBE_DEADLINE)
}

fn without_tooltips(effects: Vec<Effect>) -> Vec<Effect> {
    effects
        .into_iter()
        .filter(|effect| !matches!(effect, Effect::Tooltip(_)))
        .collect()
}

/// A shell that is up, with no quit in progress.
fn ready_shell() -> Shell {
    let mut shell = Shell::default();
    shell.step(Event::ServiceRunning);
    shell.step(Event::ServerAnswered);
    shell
}

fn step(shell: &mut Shell, event: Event) -> Vec<Effect> {
    without_tooltips(shell.step(event))
}

fn confirm_blockers() -> Vec<QuitBlocker> {
    vec![
        QuitBlocker {
            sysid: 2,
            name: "정찰2".to_owned(),
            reason: QuitReason::Armed,
        },
        QuitBlocker {
            sysid: 5,
            name: "5".to_owned(),
            reason: QuitReason::LinkLost,
        },
    ]
}

fn confirm_answer() -> QuitProbe {
    QuitProbe::Answered(QuitAnswer::Confirm {
        blockers: confirm_blockers(),
        links_settling: false,
    })
}

/// H1, invariant I1: nothing listens on the port, so the quit asks.
#[test]
fn quit_blocks_when_server_unreachable() {
    let port = {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    let probe = check_quit(port, Instant::now() + QUIT_PROBE_DEADLINE);
    let QuitProbe::NoAnswer(why) = probe else {
        panic!("a closed port answered: {probe:?}");
    };
    assert_eq!(
        decide_quit(probe.clone()),
        QuitDecision::ConfirmUnverified(why)
    );

    let mut shell = ready_shell();
    assert_eq!(step(&mut shell, Event::QuitRequested), [Effect::CheckQuit]);
    assert_eq!(
        step(&mut shell, Event::QuitChecked(probe)),
        [Effect::AskToQuit(QuitDecision::ConfirmUnverified(why))]
    );
}

/// H2, invariant I1: anything but a well-formed answer is no answer, and the quit asks.
#[test]
fn every_bad_answer_confirms() {
    let clear = fixture("clear.json");
    let clear = clear.trim();
    let chunked = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{clear}\r\n0\r\n\r\n",
        clear.len()
    );
    let mut oversized = clear.to_owned();
    oversized.push_str(&" ".repeat(CAP_BYTES + 1 - clear.len()));
    let truncated = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 400\r\nconnection: close\r\n\r\n{clear}"
    );
    let cases: Vec<(&str, Reply)> = vec![
        (
            "500",
            Reply::Bytes(
                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_vec(),
            ),
        ),
        (
            "403 with a clear body",
            Reply::Bytes(
                format!(
                    "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{clear}",
                    clear.len()
                )
                .into_bytes(),
            ),
        ),
        ("200 not JSON", Reply::Bytes(ok_json("clear"))),
        (
            "200 unknown verdict",
            Reply::Bytes(ok_json(r#"{"verdict":"maybe"}"#)),
        ),
        (
            "200 unknown reason",
            Reply::Bytes(ok_json(
                r#"{"verdict":"confirm","blockers":[{"sysid":2,"name":"정찰2","reason":"parked"}],"links_settling":false}"#,
            )),
        ),
        (
            "200 confirm naming nothing",
            Reply::Bytes(ok_json(
                r#"{"verdict":"confirm","blockers":[],"links_settling":false}"#,
            )),
        ),
        ("truncated body", Reply::Bytes(truncated.into_bytes())),
        ("chunked clear", Reply::Bytes(chunked.into_bytes())),
        ("clear over the cap", Reply::Bytes(ok_json(&oversized))),
    ];
    for (case, reply) in cases {
        let probe = probe(reply, QUIT_PROBE_DEADLINE);
        let QuitProbe::NoAnswer(why) = probe else {
            panic!("{case}: {probe:?}");
        };
        assert_eq!(
            decide_quit(probe),
            QuitDecision::ConfirmUnverified(why),
            "{case}"
        );
    }

    let silent = probe(Reply::Silent, SHORT);
    assert_eq!(
        silent,
        QuitProbe::NoAnswer(NoAnswer::TimedOut),
        "accepts and never answers"
    );
    assert_eq!(
        decide_quit(silent),
        QuitDecision::ConfirmUnverified(NoAnswer::TimedOut)
    );

    let head = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 1000000\r\nconnection: close\r\n\r\n".to_vec();
    let drip = probe(Reply::Drip(head), SHORT);
    assert_eq!(
        drip,
        QuitProbe::NoAnswer(NoAnswer::TimedOut),
        "the deadline covers the whole exchange, not each read"
    );
    assert_eq!(
        decide_quit(drip),
        QuitDecision::ConfirmUnverified(NoAnswer::TimedOut)
    );
}

/// H3, invariant I1: only a `clear` answer quits without asking.
#[test]
fn a_clear_check_quits_without_asking() {
    let fake = Fake::serve(Reply::Bytes(ok_json(&fixture("clear.json"))));
    let probe = check_quit(fake.port, Instant::now() + QUIT_PROBE_DEADLINE);
    assert_eq!(probe, QuitProbe::Answered(QuitAnswer::Clear));
    let requests = fake.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let request = requests[0].to_ascii_lowercase();
    assert!(
        request.starts_with(&format!("get {QUIT_CHECK_PATH} http/1.1\r\n")),
        "{request}"
    );
    assert!(
        request.contains(&format!("\r\nhost: 127.0.0.1:{}\r\n", fake.port)),
        "the server's Host check admits the request: {request}"
    );

    let mut shell = ready_shell();
    assert_eq!(step(&mut shell, Event::QuitRequested), [Effect::CheckQuit]);
    assert_eq!(step(&mut shell, Event::QuitChecked(probe)), [Effect::Exit]);
}

/// H4, invariant I1: a `confirm` waits for the operator; cancel returns to idle.
#[test]
fn a_confirm_waits_for_the_operator() {
    let cases = [
        (
            "confirm.json",
            QuitDecision::Confirm {
                blockers: confirm_blockers(),
                links_settling: false,
            },
        ),
        (
            "settling.json",
            QuitDecision::Confirm {
                blockers: Vec::new(),
                links_settling: true,
            },
        ),
    ];
    for (name, decision) in cases {
        let probe = probe_json(&fixture(name));
        let mut shell = ready_shell();
        assert_eq!(step(&mut shell, Event::QuitRequested), [Effect::CheckQuit]);
        assert_eq!(
            step(&mut shell, Event::QuitChecked(probe.clone())),
            [Effect::AskToQuit(decision.clone())],
            "{name}"
        );
        assert_eq!(
            step(&mut shell, Event::QuitAnswered { confirmed: false }),
            NOTHING,
            "{name}: cancel"
        );

        assert_eq!(
            step(&mut shell, Event::QuitRequested),
            [Effect::CheckQuit],
            "{name}: a later quit checks again"
        );
        assert_eq!(
            step(&mut shell, Event::QuitChecked(probe)),
            [Effect::AskToQuit(decision)],
            "{name}"
        );
        assert_eq!(
            step(&mut shell, Event::QuitAnswered { confirmed: true }),
            [Effect::Exit],
            "{name}: confirmed"
        );
    }
}

/// H5, invariant I1: one check and one dialog per quit; stray answers never exit.
#[test]
fn quitting_twice_checks_once() {
    let mut shell = ready_shell();
    assert_eq!(step(&mut shell, Event::QuitRequested), [Effect::CheckQuit]);
    assert_eq!(
        step(&mut shell, Event::QuitRequested),
        NOTHING,
        "a second click while checking"
    );
    assert_eq!(
        step(&mut shell, Event::QuitAnswered { confirmed: true }),
        NOTHING,
        "an answer while checking is a stale dialog's"
    );
    assert_eq!(
        step(&mut shell, Event::QuitChecked(confirm_answer())),
        [Effect::AskToQuit(QuitDecision::Confirm {
            blockers: confirm_blockers(),
            links_settling: false,
        })]
    );
    assert_eq!(
        step(&mut shell, Event::QuitRequested),
        NOTHING,
        "a click while the dialog is up"
    );
    assert_eq!(
        step(
            &mut shell,
            Event::QuitChecked(QuitProbe::Answered(QuitAnswer::Clear))
        ),
        NOTHING,
        "a check result while the dialog is up"
    );
    assert_eq!(
        step(&mut shell, Event::QuitAnswered { confirmed: false }),
        NOTHING
    );

    assert_eq!(
        step(
            &mut shell,
            Event::QuitChecked(QuitProbe::Answered(QuitAnswer::Clear))
        ),
        NOTHING,
        "a clear check with no quit in progress"
    );
    assert_eq!(
        step(&mut shell, Event::QuitAnswered { confirmed: true }),
        NOTHING,
        "a confirm with no quit in progress"
    );
    assert_eq!(
        step(&mut shell, Event::QuitRequested),
        [Effect::CheckQuit],
        "the stray events changed nothing"
    );
    assert_eq!(
        step(
            &mut shell,
            Event::QuitChecked(QuitProbe::Answered(QuitAnswer::Clear))
        ),
        [Effect::Exit]
    );
}

/// H6: the shell reads the fixtures the server's answers equal.
#[test]
fn the_shell_reads_the_server_fixtures() {
    let clear = probe_json(&fixture("clear.json"));
    assert_eq!(clear, QuitProbe::Answered(QuitAnswer::Clear));
    assert_eq!(decide_quit(clear), QuitDecision::QuitNow);

    let confirm = probe_json(&fixture("confirm.json"));
    assert_eq!(confirm, confirm_answer());
    assert_eq!(
        decide_quit(confirm),
        QuitDecision::Confirm {
            blockers: confirm_blockers(),
            links_settling: false,
        }
    );

    let settling = probe_json(&fixture("settling.json"));
    assert_eq!(
        settling,
        QuitProbe::Answered(QuitAnswer::Confirm {
            blockers: Vec::new(),
            links_settling: true,
        })
    );
    assert_eq!(
        decide_quit(settling),
        QuitDecision::Confirm {
            blockers: Vec::new(),
            links_settling: true,
        }
    );
}

/// H8, invariant I1b: a failed probe task asks, and does not lock quitting out.
#[test]
fn a_failed_probe_task_confirms() {
    assert_eq!(
        probe_finished::<&str>(Err("the probe task panicked")),
        Event::QuitChecked(QuitProbe::NoAnswer(NoAnswer::ProbeFailed))
    );
    assert_eq!(
        probe_finished::<&str>(Ok(confirm_answer())),
        Event::QuitChecked(confirm_answer())
    );

    let mut shell = ready_shell();
    assert_eq!(step(&mut shell, Event::QuitRequested), [Effect::CheckQuit]);
    assert_eq!(
        step(&mut shell, probe_finished::<&str>(Err("panicked"))),
        [Effect::AskToQuit(QuitDecision::ConfirmUnverified(
            NoAnswer::ProbeFailed
        ))]
    );
    assert_eq!(
        step(&mut shell, Event::QuitAnswered { confirmed: false }),
        NOTHING
    );
    assert_eq!(
        step(&mut shell, Event::QuitRequested),
        [Effect::CheckQuit],
        "a later quit is not locked out"
    );
}

/// H9, invariant I1b: a dialog dropped unanswered counts as cancel, exactly once.
#[test]
fn an_unanswered_dialog_counts_as_cancel() {
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let record = |delivered: &Arc<Mutex<Vec<bool>>>| {
        let delivered = Arc::clone(delivered);
        move |confirmed: bool| delivered.lock().unwrap().push(confirmed)
    };

    drop(OneAnswer::new(record(&delivered)));
    assert_eq!(*delivered.lock().unwrap(), [false], "dropped unanswered");

    delivered.lock().unwrap().clear();
    OneAnswer::new(record(&delivered)).answer(true);
    assert_eq!(
        *delivered.lock().unwrap(),
        [true],
        "answered once, and the drop adds nothing"
    );

    let mut shell = ready_shell();
    assert_eq!(step(&mut shell, Event::QuitRequested), [Effect::CheckQuit]);
    assert!(matches!(
        step(&mut shell, Event::QuitChecked(confirm_answer()))[..],
        [Effect::AskToQuit(_)]
    ));
    let answers = Arc::new(Mutex::new(Vec::new()));
    drop(OneAnswer::new(record(&answers)));
    let answers = answers.lock().unwrap().clone();
    assert_eq!(answers, [false]);
    let mut effects = Vec::new();
    for confirmed in answers {
        effects.extend(step(&mut shell, Event::QuitAnswered { confirmed }));
    }
    assert_eq!(effects, NOTHING, "no exit");
    assert_eq!(
        step(&mut shell, Event::QuitRequested),
        [Effect::CheckQuit],
        "the phase is back to idle"
    );
}
