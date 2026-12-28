//! The VWorld map key. It lives only in `var/gcs-secrets.json` under [`VWORLD_KEY`]. Responses
//! say whether it is set, logs never name it, and the test request's errors are logged without
//! their URL, which carries the key.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Collected, Empty, Limited};
use hyper::body::Incoming;
use serde::{Deserialize, Serialize};
use simi_http::{DomainError, Params};
use simi_secrets::{Secret, SecretInfo, Secrets};
use utoipa::ToSchema;

pub use ops_mission::vworld::{VWORLD_BASE_URL as VWORLD_BASE, VWORLD_KEY};
/// One background tile over Seoul.
const TEST_TILE: &str = "Base/7/49/109.png";
const TEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Enough of an error body to find a key complaint in. A longer body reads as unexpected.
const ERROR_BODY_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct VworldKeyView {
    /// `None` when no key is stored.
    pub stored: Option<SecretInfo>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VworldKeyWrite {
    /// 16 to 64 letters, digits, and hyphens, starting with a letter or digit. Surrounding
    /// spaces are dropped.
    #[schema(value_type = String)]
    pub key: Secret,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VworldTestOutcome {
    /// VWorld sent the tile.
    Ok,
    NoKey,
    /// VWorld refused the key.
    KeyRejected,
    /// VWorld could not be reached in time.
    Unreachable,
    /// VWorld answered something other than a tile or a key refusal. `http_status` says what.
    UnexpectedResponse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct VworldTest {
    pub outcome: VworldTestOutcome,
    /// VWorld's HTTP status, when it answered.
    pub http_status: Option<u16>,
}

#[derive(Clone)]
pub struct Vworld {
    secrets: Secrets,
    base: String,
    http: Client,
}

/// The legacy client never follows redirects, which would carry the key to wherever they point.
type Client = hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    Empty<Bytes>,
>;

impl Vworld {
    /// `base` is [`VWORLD_BASE`] outside tests.
    pub fn new(secrets: Secrets, base: &str) -> Vworld {
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_native_roots()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "no OS root certificates; HTTPS tests will fail");
                hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(
                    rustls::ClientConfig::builder()
                        .with_root_certificates(rustls::RootCertStore::empty())
                        .with_no_client_auth(),
                )
            })
            .https_or_http()
            .enable_http1()
            .build();
        let http =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(https);
        Vworld {
            secrets,
            base: base.trim_end_matches('/').to_owned(),
            http,
        }
    }

    /// The stored key, read now.
    pub async fn key(&self) -> Option<Secret> {
        self.secrets.lock().await.get(VWORLD_KEY)
    }

    pub async fn view(&self) -> VworldKeyView {
        VworldKeyView {
            stored: self.secrets.lock().await.info(VWORLD_KEY),
        }
    }

    pub async fn store(&self, key: &Secret) -> Result<VworldKeyView, VworldError> {
        let key = parse_key(key)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
            });
        let info = self
            .secrets
            .lock()
            .await
            .set(VWORLD_KEY, &key, now)
            .map_err(secrets_failed)?;
        Ok(VworldKeyView { stored: Some(info) })
    }

    pub async fn clear(&self) -> Result<VworldKeyView, VworldError> {
        self.secrets
            .lock()
            .await
            .remove(&[VWORLD_KEY.to_owned()])
            .map_err(secrets_failed)?;
        Ok(VworldKeyView { stored: None })
    }

    /// Asks VWorld for one tile with the stored key.
    pub async fn test(&self) -> VworldTest {
        let Some(key) = self.key().await else {
            return VworldTest {
                outcome: VworldTestOutcome::NoKey,
                http_status: None,
            };
        };
        let url = format!("{}/req/wmts/1.0.0/{}/{TEST_TILE}", self.base, key.expose());
        let request = Request::get(url).body(Empty::new()).map_err(|_| ());
        let sent = match request {
            Ok(request) => tokio::time::timeout(TEST_TIMEOUT, self.http.request(request))
                .await
                .map_err(|_| "timed out"),
            Err(()) => Err("the key does not fit in a URL"),
        };
        // Errors are logged by kind only: their text can carry the URL, and so the key.
        let result = match sent {
            Ok(Ok(response)) => classify(response).await,
            Ok(Err(error)) => {
                tracing::warn!(
                    connect = error.is_connect(),
                    "the VWorld test tile did not arrive"
                );
                UNREACHABLE
            }
            Err(why) => {
                tracing::warn!(why, "the VWorld test tile did not arrive");
                UNREACHABLE
            }
        };
        tracing::info!(outcome = ?result.outcome, http_status = ?result.http_status, "VWorld key tested");
        result
    }
}

const UNREACHABLE: VworldTest = VworldTest {
    outcome: VworldTestOutcome::Unreachable,
    http_status: None,
};

async fn classify(response: Response<Incoming>) -> VworldTest {
    let status = response.status();
    let http_status = Some(status.as_u16());
    let is_image = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("image/"));
    let outcome = if status.is_success() && is_image {
        VworldTestOutcome::Ok
    } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        VworldTestOutcome::KeyRejected
    } else {
        // VWorld names a bad key in its error body (`INCORRECT_KEY`, `UNREGISTERED_KEY`).
        let limited = Limited::new(response.into_body(), ERROR_BODY_BYTES);
        let body = tokio::time::timeout(TEST_TIMEOUT, limited.collect())
            .await
            .ok()
            .and_then(Result::ok)
            .map(Collected::to_bytes)
            .unwrap_or_default();
        let head = String::from_utf8_lossy(&body);
        if head.to_ascii_uppercase().contains("_KEY") || head.contains("인증키") {
            VworldTestOutcome::KeyRejected
        } else {
            VworldTestOutcome::UnexpectedResponse
        }
    };
    VworldTest {
        outcome,
        http_status,
    }
}

/// The key, trimmed, if it has the shape of a VWorld key. Spaces or slashes would break the
/// tile path.
fn parse_key(key: &Secret) -> Result<Secret, VworldError> {
    let key = key.expose().trim();
    if key.is_empty() {
        return Err(VworldError::Malformed { reason: "empty" });
    }
    let shaped = (16..=64).contains(&key.len())
        && key.starts_with(|c: char| c.is_ascii_alphanumeric())
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !shaped {
        return Err(VworldError::Malformed {
            reason: "malformed",
        });
    }
    Ok(Secret::new(key.to_owned()))
}

#[expect(clippy::needless_pass_by_value, reason = "shaped for map_err")]
fn secrets_failed(error: std::io::Error) -> VworldError {
    tracing::error!(%error, "the secrets file could not be written");
    VworldError::SecretsUnavailable
}

#[derive(Debug)]
pub enum VworldError {
    /// `reason` is `empty` or `malformed`.
    Malformed {
        reason: &'static str,
    },
    SecretsUnavailable,
}

impl DomainError for VworldError {
    fn code(&self) -> &'static str {
        match self {
            VworldError::Malformed { .. } => "vworld_key_malformed",
            VworldError::SecretsUnavailable => "secrets_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            VworldError::Malformed { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            VworldError::SecretsUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let VworldError::Malformed { reason } = self {
            params.insert("field".into(), "key".into());
            params.insert("reason".into(), (*reason).into());
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &["setup_map_put_vworld_key_vworld_key_malformed"]
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::extract::Path;
    use axum::response::IntoResponse;
    use axum::routing::get;

    use super::*;

    const GOOD: &str = "GOOD0000-1111-2222-3333";
    const REFUSED: &str = "REFUSED0-1111-2222-3333";
    const IN_BODY: &str = "INBODY00-1111-2222-3333";
    const BROKEN: &str = "BROKEN00-1111-2222-3333";

    async fn tile(Path((key, _rest)): Path<(String, String)>) -> axum::response::Response {
        match key.as_str() {
            GOOD => (
                [("content-type", "image/png")],
                vec![0x89, b'P', b'N', b'G'],
            )
                .into_response(),
            REFUSED => StatusCode::UNAUTHORIZED.into_response(),
            IN_BODY => (
                [("content-type", "text/xml")],
                "<error><code>INCORRECT_KEY</code></error>",
            )
                .into_response(),
            _ => StatusCode::BAD_GATEWAY.into_response(),
        }
    }

    /// A fake VWorld on loopback, and the base URL that reaches it.
    async fn fake_vworld() -> String {
        let app = Router::new().route("/req/wmts/1.0.0/{key}/{*rest}", get(tile));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    async fn tested(vworld: &Vworld, key: &str) -> VworldTest {
        vworld.store(&Secret::new(key.into())).await.unwrap();
        vworld.test().await
    }

    #[tokio::test]
    async fn vworld_test_reports_status() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
        let vworld = Vworld::new(secrets, &fake_vworld().await);
        let outcome = |outcome, status| VworldTest {
            outcome,
            http_status: status,
        };
        assert_eq!(vworld.test().await, outcome(VworldTestOutcome::NoKey, None));
        assert_eq!(
            tested(&vworld, GOOD).await,
            outcome(VworldTestOutcome::Ok, Some(200))
        );
        assert_eq!(
            tested(&vworld, REFUSED).await,
            outcome(VworldTestOutcome::KeyRejected, Some(401))
        );
        assert_eq!(
            tested(&vworld, IN_BODY).await,
            outcome(VworldTestOutcome::KeyRejected, Some(200))
        );
        assert_eq!(
            tested(&vworld, BROKEN).await,
            outcome(VworldTestOutcome::UnexpectedResponse, Some(502))
        );

        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
        let unreachable = Vworld::new(secrets, &format!("http://{closed}"));
        assert_eq!(
            tested(&unreachable, GOOD).await,
            outcome(VworldTestOutcome::Unreachable, None)
        );
    }

    #[tokio::test]
    async fn a_key_is_trimmed_checked_versioned_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gcs-secrets.json");
        let vworld = Vworld::new(Secrets::open(path.clone()).unwrap(), VWORLD_BASE);
        assert_eq!(vworld.view().await.stored, None);
        for (bad, reason) in [
            ("   ", "empty"),
            ("short", "malformed"),
            ("has/a/slash/in/it/0000", "malformed"),
            ("-leading-hyphen-0000", "malformed"),
        ] {
            match vworld.store(&Secret::new(bad.into())).await {
                Err(VworldError::Malformed { reason: got }) => assert_eq!(got, reason, "{bad}"),
                other => panic!("{bad}: {other:?}"),
            }
        }
        let first = vworld
            .store(&Secret::new(format!("  {GOOD} ")))
            .await
            .unwrap();
        assert_eq!(first.stored.unwrap().version, 1);
        let second = vworld.store(&Secret::new(GOOD.into())).await.unwrap();
        assert_eq!(second.stored.unwrap().version, 2);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains(&format!("\"{GOOD}\"")), "stored trimmed");
        assert_eq!(vworld.clear().await.unwrap().stored, None);
        assert_eq!(vworld.view().await.stored, None);
        assert!(!std::fs::read_to_string(&path).unwrap().contains(GOOD));
    }
}
