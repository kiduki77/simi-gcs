//! G7-05 frozen acceptance tests: `/api/assistant/v1/speech/*` over the real router and gate,
//! with a fake decoder and a fake synthesizer. Every interleaving is set by the fakes: a decode
//! waits for the outcome the test sends, and a held synthesis waits for the test to release it.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use assistant::voice::{
    DecodedSpeech, Decoder, SynthesisError, SynthesisJob, Synthesizer, Voice, VoiceConfig,
};
use assistant::{
    Assistant, BoxFuture, Provider, ProviderAnswer, ProviderFailure, ProviderRequest,
    ProviderStatus, Providers, ToolRegistry,
};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, Role};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tower::ServiceExt;
use unicode_normalization::UnicodeNormalization;

const PREFIX: &str = "/api/assistant/v1";
const TRANSCRIBE: &str = "/api/assistant/v1/speech/transcribe";
const SYNTHESIZE: &str = "/api/assistant/v1/speech/synthesize";
const MODEL_FILES: [&str; 3] = ["model.bin", "config.json", "vocabulary.txt"];
/// 44 + 30 s of 16 kHz PCM16 + 1024, the old `MAX_WAV_BYTES`.
const BYTE_CAP: usize = 961_068;
/// Long enough that no synthesis a test lets finish can reach it.
const NO_DEADLINE: Duration = Duration::from_secs(3600);

/// `x-test-actor: admin` or `operator` is a logged-in user; no header is no session.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> simi_http::BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: if name == "admin" { 1 } else { 2 },
                username: name.to_owned(),
                role: if name == "admin" {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> simi_http::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// Always ready, always answers "네.".
struct ReadyProvider;

impl Provider for ReadyProvider {
    fn status<'a>(&'a self, _: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        Box::pin(async { ProviderStatus::Ready })
    }

    fn answer<'a>(
        &'a self,
        _: ProviderRequest,
        _: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        Box::pin(async {
            Ok(ProviderAnswer {
                model: "fake-model".to_owned(),
                answer: serde_json::from_value(
                    json!({ "reply": "네.", "facts": [], "guesses": [], "next_checks": [] }),
                )
                .unwrap(),
            })
        })
    }
}

/// What the fake decoder does with the next recording.
enum Outcome {
    Heard(DecodedSpeech),
    Fails(String),
    Panics,
}

/// Shared by the loader, every decoder it made, and the test.
struct Engine {
    outcomes: Mutex<Receiver<Outcome>>,
    started: UnboundedSender<usize>,
    decodes: AtomicUsize,
    loads: AtomicUsize,
    failing_loads: Mutex<usize>,
}

struct FakeDecoder(Arc<Engine>);

impl Decoder for FakeDecoder {
    fn decode(&mut self, samples: &[f32]) -> Result<DecodedSpeech, String> {
        self.0.decodes.fetch_add(1, Ordering::SeqCst);
        let _ = self.0.started.send(samples.len());
        let outcome = self
            .0
            .outcomes
            .lock()
            .unwrap()
            .recv()
            .expect("the test sends an outcome for every decode");
        match outcome {
            Outcome::Heard(decoded) => Ok(decoded),
            Outcome::Fails(error) => Err(error),
            Outcome::Panics => panic!("the fake decoder panics"),
        }
    }
}

fn load(engine: &Arc<Engine>) -> Result<Box<dyn Decoder>, String> {
    engine.loads.fetch_add(1, Ordering::SeqCst);
    let mut failing = engine.failing_loads.lock().unwrap();
    if *failing > 0 {
        *failing -= 1;
        return Err("the fake model does not load".to_owned());
    }
    Ok(Box::new(FakeDecoder(Arc::clone(engine))))
}

/// What the fake synthesizer does with the next text.
enum Step {
    Reply(Vec<u8>),
    FailLater,
    FailToStart,
    NoKoreanVoice,
    Unsupported,
    /// Keeps the job running until the test releases it, or forever.
    Hold,
}

type Done = SyncSender<Result<Vec<u8>, SynthesisError>>;

struct FakeSynth {
    steps: Mutex<VecDeque<Step>>,
    texts: Mutex<Vec<String>>,
    held: Mutex<VecDeque<Done>>,
    cancels: Arc<AtomicUsize>,
    started: UnboundedSender<String>,
}

/// Puts the result on `done` before `start` returns when the channel has room, so a reply never
/// depends on how fast a thread runs.
fn deliver(done: Done, result: Result<Vec<u8>, SynthesisError>) {
    match done.try_send(result) {
        Ok(()) | Err(TrySendError::Disconnected(_)) => {}
        Err(TrySendError::Full(result)) => {
            std::thread::spawn(move || {
                let _ = done.send(result);
            });
        }
    }
}

impl Synthesizer for FakeSynth {
    fn start(&self, text: &str, done: Done) -> Result<SynthesisJob, SynthesisError> {
        self.texts.lock().unwrap().push(text.to_owned());
        let _ = self.started.send(text.to_owned());
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("the test scripts every synthesis");
        let failed = || SynthesisError::Failed("the fake voice failed".to_owned());
        match step {
            Step::Reply(bytes) => deliver(done, Ok(bytes)),
            Step::FailLater => deliver(done, Err(failed())),
            Step::FailToStart => return Err(failed()),
            Step::NoKoreanVoice => return Err(SynthesisError::NoKoreanVoice),
            Step::Unsupported => return Err(SynthesisError::Unsupported),
            Step::Hold => self.held.lock().unwrap().push_back(done),
        }
        let cancels = Arc::clone(&self.cancels);
        Ok(SynthesisJob::new(move || {
            cancels.fetch_add(1, Ordering::SeqCst);
        }))
    }
}

#[derive(Debug)]
struct Reply {
    status: StatusCode,
    content_type: Option<String>,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| {
            panic!(
                "{} answered a body that is not JSON: {}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

/// The error's params, after checking its status and code.
#[track_caller]
fn assert_error(reply: &Reply, status: StatusCode, code: &str) -> Value {
    assert_eq!(reply.status, status, "{reply:?}");
    let body = reply.json();
    assert_eq!(body["code"], code, "{body}");
    body["params"].clone()
}

#[track_caller]
fn assert_text(reply: &Reply, text: &str) {
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    assert_eq!(reply.json()["text"], text, "{reply:?}");
}

#[derive(Clone, Copy)]
enum ModelFiles {
    All,
    None,
}

struct Options {
    model: ModelFiles,
    synth_deadline: Duration,
    connect: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            model: ModelFiles::All,
            synth_deadline: NO_DEADLINE,
            connect: true,
        }
    }
}

struct Server {
    router: Router,
    openapi: Value,
    registry: ToolRegistry,
    model_dir: TempDir,
    engine: Arc<Engine>,
    outcomes: Sender<Outcome>,
    decode_started: tokio::sync::Mutex<UnboundedReceiver<usize>>,
    synth: Arc<FakeSynth>,
    synth_started: tokio::sync::Mutex<UnboundedReceiver<String>>,
    _dir: TempDir,
}

fn place_model(dir: &Path) {
    for name in MODEL_FILES {
        std::fs::write(dir.join(name), b"fake").unwrap();
    }
}

async fn server(options: Options) -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, assistant::MIGRATIONS])
        .await
        .unwrap();
    let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
    let provider: Arc<dyn Provider> = Arc::new(ReadyProvider);
    let assistant = Assistant::new(
        store.clone(),
        secrets,
        Providers {
            claude_code: Arc::clone(&provider),
            codex: provider,
        },
        Arc::new(SystemTime::now),
    );
    let mut settings = assistant.settings().await.unwrap();
    settings.enabled.claude_code = true;
    assistant.replace_settings(settings).await.unwrap();

    let model_dir = TempDir::new().unwrap();
    if let ModelFiles::All = options.model {
        place_model(model_dir.path());
    }
    let (outcomes, outcomes_rx) = std::sync::mpsc::channel();
    let (decode_tx, decode_started) = unbounded_channel();
    let engine = Arc::new(Engine {
        outcomes: Mutex::new(outcomes_rx),
        started: decode_tx,
        decodes: AtomicUsize::new(0),
        loads: AtomicUsize::new(0),
        failing_loads: Mutex::new(0),
    });
    let (synth_tx, synth_started) = unbounded_channel();
    let synth = Arc::new(FakeSynth {
        steps: Mutex::new(VecDeque::new()),
        texts: Mutex::new(Vec::new()),
        held: Mutex::new(VecDeque::new()),
        cancels: Arc::new(AtomicUsize::new(0)),
        started: synth_tx,
    });
    if options.connect {
        let loader_engine = Arc::clone(&engine);
        let voice = Voice::open(
            VoiceConfig {
                model_dir: model_dir.path().to_path_buf(),
                synth_deadline: options.synth_deadline,
            },
            move |_: &Path| load(&loader_engine),
            Arc::clone(&synth) as Arc<dyn Synthesizer>,
        );
        assistant.connect_voice(voice);
    }

    let api = Api::new(ApiContext::new(store, Arc::new(FakeAuth))).nest(PREFIX, assistant.routes());
    let routes: Vec<_> = api.routes().collect();
    let (router, openapi) = api.into_parts();
    let registry = ToolRegistry::new(routes, &openapi);
    Server {
        router,
        openapi: serde_json::to_value(&openapi).unwrap(),
        registry,
        model_dir,
        engine,
        outcomes,
        decode_started: tokio::sync::Mutex::new(decode_started),
        synth,
        synth_started: tokio::sync::Mutex::new(synth_started),
        _dir: dir,
    }
}

async fn send(router: Router, request: Request<Body>) -> Reply {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| value.to_str().unwrap().to_owned());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Reply {
        status,
        content_type,
        body,
    }
}

fn request(path: &str, actor: Option<&str>, content_type: &str, body: Body) -> Request<Body> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, content_type);
    if let Some(actor) = actor {
        request = request.header("x-test-actor", actor);
    }
    request.body(body).unwrap()
}

fn synthesize_request(actor: Option<&str>, text: &str) -> Request<Body> {
    request(
        SYNTHESIZE,
        actor,
        "application/json",
        Body::from(json!({ "text": text }).to_string()),
    )
}

impl Server {
    async fn transcribe(&self, wav: Vec<u8>) -> Reply {
        send(
            self.router.clone(),
            request(TRANSCRIBE, Some("operator"), "audio/wav", Body::from(wav)),
        )
        .await
    }

    fn spawn_transcribe(&self, wav: Vec<u8>) -> JoinHandle<Reply> {
        let router = self.router.clone();
        tokio::spawn(async move {
            send(
                router,
                request(TRANSCRIBE, Some("operator"), "audio/wav", Body::from(wav)),
            )
            .await
        })
    }

    async fn synthesize(&self, text: &str) -> Reply {
        send(
            self.router.clone(),
            synthesize_request(Some("operator"), text),
        )
        .await
    }

    fn spawn_synthesize(&self, text: &str) -> JoinHandle<Reply> {
        let router = self.router.clone();
        let request = synthesize_request(Some("operator"), text);
        tokio::spawn(async move { send(router, request).await })
    }

    async fn turn(&self, utterance: &str) -> (StatusCode, Value) {
        let body = json!({
            "utterance": utterance,
            "conversation_id": null,
            "utc_offset_minutes": 540,
            "context": { "route": "/gcs/ops", "sysid": null, "sortie": null },
        });
        let reply = send(
            self.router.clone(),
            request(
                &format!("{PREFIX}/turns"),
                Some("operator"),
                "application/json",
                Body::from(body.to_string()),
            ),
        )
        .await;
        (reply.status, reply.json())
    }

    async fn providers(&self) -> StatusCode {
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("{PREFIX}/providers"))
            .header("x-test-actor", "operator")
            .body(Body::empty())
            .unwrap();
        send(self.router.clone(), request).await.status
    }

    fn will(&self, outcome: Outcome) {
        self.outcomes.send(outcome).unwrap();
    }

    fn will_hear(&self, text: &str) {
        self.will(Outcome::Heard(DecodedSpeech {
            text: text.to_owned(),
            no_speech_prob: 0.01,
            avg_logprob: -0.2,
        }));
    }

    /// The sample count of the next recording the decoder starts on.
    async fn decode_started(&self) -> usize {
        self.decode_started
            .lock()
            .await
            .recv()
            .await
            .expect("the decoder starts")
    }

    fn decodes(&self) -> usize {
        self.engine.decodes.load(Ordering::SeqCst)
    }

    fn loads(&self) -> usize {
        self.engine.loads.load(Ordering::SeqCst)
    }

    fn script(&self, steps: impl IntoIterator<Item = Step>) {
        self.synth.steps.lock().unwrap().extend(steps);
    }

    async fn synth_started(&self) -> String {
        self.synth_started
            .lock()
            .await
            .recv()
            .await
            .expect("the synthesizer starts")
    }

    /// Finishes the oldest held synthesis with `bytes`.
    fn release(&self, bytes: &[u8]) {
        let done = self
            .synth
            .held
            .lock()
            .unwrap()
            .pop_front()
            .expect("a held synthesis");
        let _ = done.send(Ok(bytes.to_vec()));
    }

    fn cancels(&self) -> usize {
        self.synth.cancels.load(Ordering::SeqCst)
    }

    /// One transcription decoding (held by the fake decoder) and one waiting. Of the two sent
    /// after the first, neither can finish while the decoder is held unless it was refused at
    /// the door, so the first to finish must be the refusal.
    async fn fill_transcribe(
        &self,
        held: Vec<u8>,
        extra: &[u8],
    ) -> (JoinHandle<Reply>, JoinHandle<Reply>) {
        let held = self.spawn_transcribe(held);
        self.decode_started().await;
        let mut b = self.spawn_transcribe(extra.to_vec());
        let mut c = self.spawn_transcribe(extra.to_vec());
        let (first, busy) = tokio::select! {
            reply = &mut b => (0, reply.unwrap()),
            reply = &mut c => (1, reply.unwrap()),
        };
        assert_error(&busy, StatusCode::TOO_MANY_REQUESTS, "speech_busy");
        (held, if first == 0 { c } else { b })
    }

    /// Two transcriptions are admitted at once and a third is refused, so no slot leaked.
    async fn assert_transcribe_admits_two(&self) {
        let (held, waiting) = self
            .fill_transcribe(speech_wav(1.0), &speech_wav(1.0))
            .await;
        self.will_hear("하나");
        assert_text(&held.await.unwrap(), "하나");
        self.will_hear("둘");
        assert_text(&waiting.await.unwrap(), "둘");
    }

    /// One synthesis running (held by the fake) and one waiting; the first of the other two to
    /// finish must be the refusal. The waiting one will answer `b"second"`.
    async fn fill_synthesize(&self) -> (JoinHandle<Reply>, JoinHandle<Reply>) {
        self.script([Step::Hold, Step::Reply(b"second".to_vec())]);
        let held = self.spawn_synthesize("첫 문장");
        self.synth_started().await;
        let mut b = self.spawn_synthesize("둘째 문장");
        let mut c = self.spawn_synthesize("둘째 문장");
        let (first, busy) = tokio::select! {
            reply = &mut b => (0, reply.unwrap()),
            reply = &mut c => (1, reply.unwrap()),
        };
        assert_error(&busy, StatusCode::TOO_MANY_REQUESTS, "speech_busy");
        (held, if first == 0 { c } else { b })
    }

    async fn drain_synthesize(&self, held: JoinHandle<Reply>, waiting: JoinHandle<Reply>) {
        self.release(b"first");
        let held = held.await.unwrap();
        assert_eq!(held.status, StatusCode::OK, "{held:?}");
        assert_eq!(held.body, b"first");
        let waiting = waiting.await.unwrap();
        assert_eq!(waiting.status, StatusCode::OK, "{waiting:?}");
        assert_eq!(waiting.body, b"second");
    }

    async fn assert_synthesize_admits_two(&self) {
        let (held, waiting) = self.fill_synthesize().await;
        self.drain_synthesize(held, waiting).await;
    }
}

/// A WAV of 16 kHz mono PCM16 whose data chunk declares `declared` bytes and holds `data`.
fn wav_with(declared: u32, riff_size: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&16_000_u32.to_le_bytes());
    out.extend_from_slice(&32_000_u32.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&declared.to_le_bytes());
    out.extend_from_slice(data);
    out
}

fn wav(data: &[u8]) -> Vec<u8> {
    let declared = u32::try_from(data.len()).unwrap();
    wav_with(declared, 36 + declared, data)
}

/// A 440 Hz tone at -20 dBFS: loud enough for the speech gate.
fn tone(samples: usize) -> Vec<u8> {
    (0..samples)
        .flat_map(|i| {
            let phase =
                std::f64::consts::TAU * 440.0 * f64::from(u32::try_from(i).unwrap()) / 16_000.0;
            let value = (phase.sin() * 3277.0).round() as i16;
            value.to_le_bytes()
        })
        .collect()
}

fn samples_of(seconds: f64) -> usize {
    (seconds * 16_000.0).round() as usize
}

fn speech_wav(seconds: f64) -> Vec<u8> {
    wav(&tone(samples_of(seconds)))
}

#[tokio::test]
async fn a_wav_becomes_text() {
    let server = server(Options::default()).await;
    server.will_hear("기체 목록 보여줘");

    let reply = server.transcribe(speech_wav(2.0)).await;

    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    assert_eq!(
        reply.json(),
        json!({ "text": "기체 목록 보여줘", "audio_seconds": 2.0 })
    );
    assert_eq!(
        server.decode_started().await,
        32_000,
        "2 s of samples reach the decoder"
    );
}

#[tokio::test]
async fn a_missing_model_turns_off_only_speech() {
    let layouts: [(&str, &[&str], bool); 3] = [
        ("no model files", &[], false),
        ("no vocabulary.txt", &["model.bin", "config.json"], false),
        (
            "vocabulary.txt is a directory",
            &["model.bin", "config.json"],
            true,
        ),
    ];
    for (layout, files, vocabulary_dir) in layouts {
        let server = server(Options {
            model: ModelFiles::None,
            ..Options::default()
        })
        .await;
        for name in files {
            std::fs::write(server.model_dir.path().join(name), b"fake").unwrap();
        }
        if vocabulary_dir {
            std::fs::create_dir(server.model_dir.path().join("vocabulary.txt")).unwrap();
        }

        let reply = server.transcribe(speech_wav(2.0)).await;

        assert_error(
            &reply,
            StatusCode::SERVICE_UNAVAILABLE,
            "speech_model_missing",
        );
        assert_eq!(server.loads(), 0, "{layout}: the loader is never called");
        assert_eq!(server.decodes(), 0, "{layout}");
        assert_eq!(server.providers().await, StatusCode::OK, "{layout}");
        let (status, turn) = server.turn("지난주 비행 몇 번 했어?").await;
        assert_eq!(status, StatusCode::OK, "{layout}: {turn}");
        assert_eq!(turn["reply"], "네.", "{layout}: {turn}");
    }
}

#[tokio::test]
async fn a_model_placed_later_loads_on_first_use() {
    let server = server(Options {
        model: ModelFiles::None,
        ..Options::default()
    })
    .await;
    let reply = server.transcribe(speech_wav(2.0)).await;
    assert_error(
        &reply,
        StatusCode::SERVICE_UNAVAILABLE,
        "speech_model_missing",
    );
    assert_eq!(server.loads(), 0);

    place_model(server.model_dir.path());
    server.will_hear("네");
    let reply = server.transcribe(speech_wav(2.0)).await;

    assert_text(&reply, "네");
    assert_eq!(server.loads(), 1, "loaded on first use, with no restart");
}

#[tokio::test]
async fn a_failed_load_is_retried_on_the_next_request() {
    let server = server(Options {
        model: ModelFiles::None,
        ..Options::default()
    })
    .await;
    place_model(server.model_dir.path());
    *server.engine.failing_loads.lock().unwrap() = 1;

    let reply = server.transcribe(speech_wav(2.0)).await;
    assert_error(
        &reply,
        StatusCode::SERVICE_UNAVAILABLE,
        "speech_model_failed",
    );
    assert_eq!(server.loads(), 1);

    server.will_hear("네");
    let reply = server.transcribe(speech_wav(2.0)).await;
    assert_text(&reply, "네");
    assert_eq!(server.loads(), 2, "the next request loads again");
}

#[tokio::test]
async fn a_decoder_failure_or_panic_fails_one_request() {
    let server = server(Options::default()).await;

    server.will(Outcome::Fails("the decoder failed".to_owned()));
    let reply = server.transcribe(speech_wav(2.0)).await;
    assert_error(
        &reply,
        StatusCode::SERVICE_UNAVAILABLE,
        "speech_model_failed",
    );

    server.will(Outcome::Panics);
    let reply = server.transcribe(speech_wav(2.0)).await;
    assert_error(
        &reply,
        StatusCode::SERVICE_UNAVAILABLE,
        "speech_model_failed",
    );

    server.will_hear("네");
    let reply = server.transcribe(speech_wav(2.0)).await;
    assert_text(&reply, "네");
    server.assert_transcribe_admits_two().await;
}

#[tokio::test]
async fn a_third_concurrent_request_is_busy() {
    let server = server(Options::default()).await;

    let (held, waiting) = server
        .fill_transcribe(speech_wav(2.0), &speech_wav(2.0))
        .await;
    assert_eq!(server.decodes(), 1, "a refused request is never decoded");

    server.will_hear("하나");
    assert_text(&held.await.unwrap(), "하나");
    server.will_hear("둘");
    assert_text(&waiting.await.unwrap(), "둘");

    server.will_hear("셋");
    assert_text(&server.transcribe(speech_wav(2.0)).await, "셋");
    assert_eq!(server.decodes(), 3);
}

#[tokio::test]
async fn a_dropped_waiting_request_is_not_decoded() {
    let server = server(Options::default()).await;
    let (held, waiting) = server
        .fill_transcribe(speech_wav(2.0), &speech_wav(3.0))
        .await;

    waiting.abort();
    assert!(
        waiting.await.unwrap_err().is_cancelled(),
        "the waiting request's client went away"
    );
    server.will_hear("첫째");
    assert_text(&held.await.unwrap(), "첫째");

    let next = server.spawn_transcribe(speech_wav(1.0));
    assert_eq!(
        server.decode_started().await,
        16_000,
        "the decoder goes from the first request to the next one; the 3 s recording is skipped"
    );
    server.will_hear("셋째");
    assert_text(&next.await.unwrap(), "셋째");
    assert_eq!(server.decodes(), 2);
    server.assert_transcribe_admits_two().await;
}

#[tokio::test]
async fn an_oversized_body_is_refused_unread() {
    let server = server(Options::default()).await;
    let mut body = wav_with(u32::MAX, u32::MAX, &[]);
    body.extend(tone(1_000_000));
    let pulled = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&pulled);
    let stream = futures_util::stream::iter(body).map(move |byte| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok::<_, Infallible>(Bytes::from(vec![byte]))
    });

    let reply = send(
        server.router.clone(),
        request(
            TRANSCRIBE,
            Some("operator"),
            "audio/wav",
            Body::from_stream(stream),
        ),
    )
    .await;

    assert_error(
        &reply,
        StatusCode::PAYLOAD_TOO_LARGE,
        "speech_audio_too_large",
    );
    let pulled = pulled.load(Ordering::SeqCst);
    assert!(
        pulled <= BYTE_CAP + 1,
        "{pulled} bytes were read from a body over the cap"
    );
    assert_eq!(server.decodes(), 0);
}

#[tokio::test]
async fn audio_over_30_seconds_is_too_large() {
    let server = server(Options::default()).await;
    let body = speech_wav(30.02);
    assert!(body.len() <= BYTE_CAP, "under the byte cap, over 30 s");

    let reply = server.transcribe(body).await;

    assert_error(
        &reply,
        StatusCode::PAYLOAD_TOO_LARGE,
        "speech_audio_too_large",
    );
    assert_eq!(server.decodes(), 0, "the decoder is not called");
}

#[tokio::test]
async fn wav_sizes_come_from_the_bytes_present() {
    let server = server(Options::default()).await;
    let two_seconds = tone(32_000);
    let mut odd = two_seconds.clone();
    odd.push(0x55);
    let odd_size = u32::try_from(odd.len()).unwrap();
    let cases = [
        ("2 s and 1 byte", wav_with(odd_size, 36 + odd_size, &odd)),
        (
            "a data size of 0xFFFFFFFF",
            wav_with(u32::MAX, u32::MAX, &two_seconds),
        ),
        (
            "a data size larger than the body",
            wav_with(100_000, 100_036, &two_seconds),
        ),
    ];
    for (name, body) in cases {
        server.will_hear("네");
        let reply = server.transcribe(body).await;
        assert_eq!(reply.status, StatusCode::OK, "{name}: {reply:?}");
        assert_eq!(
            reply.json(),
            json!({ "text": "네", "audio_seconds": 2.0 }),
            "{name}"
        );
        assert_eq!(
            server.decode_started().await,
            32_000,
            "{name}: samples come from the bytes present"
        );
    }

    let decodes = server.decodes();
    let long = wav_with(u32::MAX, u32::MAX, &tone(samples_of(30.02)));
    assert!(long.len() <= BYTE_CAP);
    let reply = server.transcribe(long).await;
    assert_error(
        &reply,
        StatusCode::PAYLOAD_TOO_LARGE,
        "speech_audio_too_large",
    );
    assert_eq!(
        server.decodes(),
        decodes,
        "30 s is judged on the samples present, not the header size"
    );
}

#[tokio::test]
async fn trailing_punctuation_never_hides_a_command() {
    let server = server(Options::default()).await;
    for heard in [
        "230번 이륙해?",
        "230번 이륙해.",
        "230번 이륙해！",
        "230번 이륙해？",
        "230번 이륙해?!",
    ] {
        server.will_hear(heard);
        let reply = server.transcribe(speech_wav(2.0)).await;
        assert_text(&reply, "230번 이륙해");
    }

    let (status, turn) = server.turn("230번 이륙해").await;

    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(turn["answered_by"], json!({ "by": "fast_path" }), "{turn}");
    assert_eq!(
        turn["refusal"],
        json!({ "kind": "vehicle_command", "sysids": [230] }),
        "{turn}"
    );
}

/// Every log line of this test binary, at TRACE, from every thread.
fn captured_logs() -> &'static Mutex<Vec<u8>> {
    static LOGS: OnceLock<&'static Mutex<Vec<u8>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs: &'static Mutex<Vec<u8>> = Box::leak(Box::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || LogWriter(logs))
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
        logs
    })
}

struct LogWriter(&'static Mutex<Vec<u8>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn speech_is_never_logged() {
    let logs = captured_logs();
    tracing::trace!("log capture is on");
    let server = server(Options::default()).await;
    let audio: Vec<u8> = b"AUDIOMARKER!"
        .iter()
        .copied()
        .cycle()
        .take(64_000)
        .collect();

    server.will_hear("비밀문장 기체 목록 보여줘 QZXJ");
    let reply = server.transcribe(wav(&audio)).await;
    assert_text(&reply, "비밀문장 기체 목록 보여줘 QZXJ");
    server.will(Outcome::Fails("the decoder failed".to_owned()));
    let reply = server.transcribe(wav(&audio)).await;
    assert_error(
        &reply,
        StatusCode::SERVICE_UNAVAILABLE,
        "speech_model_failed",
    );

    server.script([
        Step::Reply(b"RIFF-WAVBYTES-MARK".to_vec()),
        Step::FailLater,
        Step::FailToStart,
    ]);
    for status in [
        StatusCode::OK,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        let reply = server.synthesize("읽어 줄 비밀문장 WQKV").await;
        assert_eq!(reply.status, status, "{reply:?}");
    }

    let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
    assert!(text.contains("log capture is on"), "the capture works");
    for secret in [
        "비밀문장",
        "QZXJ",
        "WQKV",
        "AUDIOMARK",
        "415544494f4d41524b",
        "415544494F4D41524B",
        "QVVESU9NQVJL",
        "65, 85, 68, 73, 79",
        "WAVBYTES",
    ] {
        assert!(
            !text.contains(secret),
            "a log line holds speech content ({secret}):\n{text}"
        );
    }
}

#[tokio::test]
async fn speech_routes_need_a_session_and_are_no_tools() {
    let server = server(Options::default()).await;

    let reply = send(
        server.router.clone(),
        request(TRANSCRIBE, None, "audio/wav", Body::from(speech_wav(2.0))),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{reply:?}");
    let reply = send(
        server.router.clone(),
        synthesize_request(None, "안녕하세요"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{reply:?}");
    assert_eq!(server.decodes(), 0);
    assert!(server.synth.texts.lock().unwrap().is_empty());

    server.will_hear("네");
    assert_text(&server.transcribe(speech_wav(2.0)).await, "네");
    server.script([Step::Reply(b"wav".to_vec())]);
    assert_eq!(server.synthesize("안녕하세요").await.status, StatusCode::OK);

    for path in [TRANSCRIBE, SYNTHESIZE] {
        assert!(
            server.openapi["paths"][path]["post"].is_object(),
            "POST {path} is in the OpenAPI document"
        );
        let tools: Vec<&str> = server
            .registry
            .iter()
            .filter(|tool| tool.path == path)
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(tools.is_empty(), "{path} is offered as a tool: {tools:?}");
    }
}

#[tokio::test]
async fn text_becomes_wav() {
    let server = server(Options::default()).await;
    let wav_bytes = b"RIFF\x24\x00\x00\x00WAVEfake voice bytes".to_vec();
    server.script([Step::Reply(wav_bytes.clone())]);
    let text = "230번 기체가  착륙했습니다.\n고도 0 m.";
    let decomposed: String = text.nfd().collect();
    assert_ne!(decomposed, text);

    let reply = server.synthesize(&decomposed).await;

    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    assert_eq!(reply.content_type.as_deref(), Some("audio/wav"));
    assert_eq!(reply.body, wav_bytes, "the synthesizer's bytes, unchanged");
    assert_eq!(
        *server.synth.texts.lock().unwrap(),
        [text],
        "the synthesizer gets the text NFC-normalized and otherwise verbatim"
    );
}

#[tokio::test]
async fn no_local_korean_voice_is_503() {
    let connected = server(Options::default()).await;
    connected.script([Step::NoKoreanVoice, Step::Unsupported]);
    for reason in ["no_korean_voice", "unsupported_platform"] {
        let reply = connected.synthesize("안녕하세요").await;
        let params = assert_error(
            &reply,
            StatusCode::SERVICE_UNAVAILABLE,
            "speech_voice_missing",
        );
        assert_eq!(params, json!({ "reason": reason }));
    }

    let unconnected = server(Options {
        connect: false,
        ..Options::default()
    })
    .await;
    let reply = unconnected.synthesize("안녕하세요").await;
    let params = assert_error(
        &reply,
        StatusCode::SERVICE_UNAVAILABLE,
        "speech_voice_missing",
    );
    assert_eq!(params, json!({ "reason": "not_connected" }));
    let reply = unconnected.transcribe(speech_wav(2.0)).await;
    assert_error(
        &reply,
        StatusCode::SERVICE_UNAVAILABLE,
        "speech_model_missing",
    );
}

#[tokio::test]
async fn synthesis_failure_and_busy() {
    let server = server(Options::default()).await;
    server.script([Step::FailToStart, Step::FailLater]);
    for _ in 0..2 {
        let reply = server.synthesize("안녕하세요").await;
        assert_error(
            &reply,
            StatusCode::SERVICE_UNAVAILABLE,
            "speech_synthesis_failed",
        );
    }

    let (held, waiting) = server.fill_synthesize().await;
    assert_eq!(
        server.synth.texts.lock().unwrap().len(),
        3,
        "a refused request never reaches the synthesizer"
    );
    server.drain_synthesize(held, waiting).await;
    server.assert_synthesize_admits_two().await;
}

#[tokio::test]
async fn a_hung_synthesis_is_cancelled_and_frees_its_slot() {
    let server = server(Options {
        synth_deadline: Duration::from_millis(500),
        ..Options::default()
    })
    .await;
    server.script([Step::Hold]);

    let reply = server.synthesize("끝나지 않는 문장").await;

    assert_error(
        &reply,
        StatusCode::SERVICE_UNAVAILABLE,
        "speech_synthesis_failed",
    );
    assert_eq!(server.cancels(), 1, "the hung job was cancelled once");

    server.release(b"LATE");
    server.script([Step::Reply(b"NEXT".to_vec())]);
    let reply = server.synthesize("다음 문장").await;
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    assert_eq!(reply.body, b"NEXT", "a late result is dropped");
    assert_eq!(server.cancels(), 1);
}

#[tokio::test]
async fn routes_do_not_share_admission() {
    let server = server(Options::default()).await;

    let (held, waiting) = server
        .fill_transcribe(speech_wav(1.0), &speech_wav(1.0))
        .await;
    server.script([Step::Reply(b"spoken".to_vec())]);
    let reply = server.synthesize("안녕하세요").await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "two transcriptions in flight leave synthesis free: {reply:?}"
    );
    server.will_hear("하나");
    assert_text(&held.await.unwrap(), "하나");
    server.will_hear("둘");
    assert_text(&waiting.await.unwrap(), "둘");

    let (held, waiting) = server.fill_synthesize().await;
    server.will_hear("셋");
    let reply = server.transcribe(speech_wav(1.0)).await;
    assert_text(&reply, "셋");
    server.drain_synthesize(held, waiting).await;
}
