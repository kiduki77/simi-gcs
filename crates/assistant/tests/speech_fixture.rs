//! G7-05 frozen acceptance test: the real model under `SIMI_SPEECH_MODEL_DIR` (default
//! `var/speech-model`) transcribes the 10 Korean fixture recordings through the HTTP route.
//! Ignored without the model, so it shows as ignored, never as passed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, SystemTime};

use assistant::voice::{
    Decoder, SpeechModel, SynthesisError, SynthesisJob, Synthesizer, Voice, VoiceConfig,
};
use assistant::{
    Assistant, BoxFuture, Provider, ProviderAnswer, ProviderFailure, ProviderRequest,
    ProviderStatus, Providers,
};
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use regex::Regex;
use serde_json::Value;
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, Role};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

/// Word errors over reference words, summed over every file.
const MAX_WORD_ERROR_RATE: f64 = 0.25;
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/speech");

struct OperatorAuth;

impl Authenticator for OperatorAuth {
    fn identify<'a>(
        &'a self,
        _: &'a HeaderMap,
    ) -> simi_http::BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 2,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> simi_http::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct NoProvider;

impl Provider for NoProvider {
    fn status<'a>(&'a self, _: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        Box::pin(async { ProviderStatus::NotInstalled })
    }

    fn answer<'a>(
        &'a self,
        _: ProviderRequest,
        _: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        Box::pin(async { Err(ProviderFailure::Unreachable) })
    }
}

struct NoVoice;

impl Synthesizer for NoVoice {
    fn start(
        &self,
        _: &str,
        _: SyncSender<Result<Vec<u8>, SynthesisError>>,
    ) -> Result<SynthesisJob, SynthesisError> {
        Err(SynthesisError::Unsupported)
    }
}

fn model_dir() -> PathBuf {
    std::env::var_os("SIMI_SPEECH_MODEL_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../var/speech-model"),
        PathBuf::from,
    )
}

fn words(text: &str) -> Vec<String> {
    let punctuation = Regex::new(r"\p{P}").unwrap();
    punctuation
        .replace_all(text, " ")
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn digit_runs(text: &str) -> Vec<String> {
    let digits = Regex::new(r"[0-9]+").unwrap();
    digits
        .find_iter(text)
        .map(|run| run.as_str().to_owned())
        .collect()
}

/// Substitutions, insertions and deletions that turn `heard` into `expected`.
fn word_errors(expected: &[String], heard: &[String]) -> usize {
    let mut row: Vec<usize> = (0..=heard.len()).collect();
    for (i, want) in expected.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, got) in heard.iter().enumerate() {
            let substitution = diagonal + usize::from(want != got);
            diagonal = row[j + 1];
            row[j + 1] = substitution.min(row[j] + 1).min(row[j + 1] + 1);
        }
    }
    row[heard.len()]
}

#[tokio::test]
#[ignore = "needs var/speech-model"]
async fn transcribe_fixture_korean() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, assistant::MIGRATIONS])
        .await
        .unwrap();
    let provider: Arc<dyn Provider> = Arc::new(NoProvider);
    let assistant = Assistant::new(
        store.clone(),
        Secrets::open(dir.path().join("gcs-secrets.json")).unwrap(),
        Providers {
            claude_code: Arc::clone(&provider),
            codex: provider,
        },
        Arc::new(SystemTime::now),
    );
    assistant.connect_voice(Voice::open(
        VoiceConfig {
            model_dir: model_dir(),
            synth_deadline: Duration::from_secs(20),
        },
        |dir: &Path| SpeechModel::load(dir).map(|model| Box::new(model) as Box<dyn Decoder>),
        Arc::new(NoVoice),
    ));
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(OperatorAuth)))
        .nest("/api/assistant/v1", assistant.routes())
        .into_parts();

    let expected = std::fs::read_to_string(format!("{FIXTURES}/expected.tsv")).unwrap();
    let rows: Vec<(&str, &str)> = expected
        .lines()
        .skip(1)
        .map(|line| line.split_once('\t').expect("file<TAB>text"))
        .collect();
    assert_eq!(rows.len(), 10, "ten fixture recordings");

    let (mut errors, mut reference_words) = (0, 0);
    let mut digit_misses = Vec::new();
    for (file, text) in rows {
        let wav = std::fs::read(format!("{FIXTURES}/{file}")).unwrap();
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/assistant/v1/speech/transcribe")
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(Body::from(wav))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::OK, "{file}: {reply}");
        let heard = reply["text"].as_str().unwrap();

        let (want, got) = (words(text), words(heard));
        let file_errors = word_errors(&want, &got);
        println!("{file}\t{file_errors}/{}\t{text}\t{heard}", want.len());
        errors += file_errors;
        reference_words += want.len();
        if digit_runs(text) != digit_runs(heard) {
            digit_misses.push(format!("{file}: expected {text:?}, heard {heard:?}"));
        }
    }

    let rate = f64::from(u32::try_from(errors).unwrap())
        / f64::from(u32::try_from(reference_words).unwrap());
    println!("word error rate {rate:.3} ({errors}/{reference_words})");
    assert!(
        digit_misses.is_empty(),
        "every digit run is exact: {digit_misses:#?}"
    );
    assert!(
        rate <= MAX_WORD_ERROR_RATE,
        "word error rate {rate:.3} is over {MAX_WORD_ERROR_RATE}"
    );
}

#[test]
fn word_errors_count_edits() {
    assert_eq!(word_errors(&words("켜 주세요"), &words("켜주세요")), 2);
    assert_eq!(
        word_errors(&words("230번 기체 이륙"), &words("230번 기체 이륙.")),
        0
    );
    assert_eq!(word_errors(&words("a b c"), &words("")), 3);
    assert_eq!(word_errors(&words(""), &words("a b")), 2);
    assert_eq!(digit_runs("230번 7번, 12"), ["230", "7", "12"]);
}
