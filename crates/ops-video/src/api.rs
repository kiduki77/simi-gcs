//! MediaMTX's control API, on loopback. MediaMTX asks the hook about every call, and the hook
//! admits only the secret this client sends.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use subtle::ConstantTimeEq as _;

/// Each call, connect to last byte.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// The paths list answer, as far as the GCS reads it.
#[derive(Debug, Clone, Deserialize)]
pub struct PathList {
    pub items: Vec<PathItem>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PathItem {
    pub name: String,
    /// MediaMTX 1.22 and later. Older ones say `ready`.
    #[serde(default)]
    pub available: Option<bool>,
    #[serde(default)]
    pub ready: Option<bool>,
    #[serde(default)]
    pub tracks2: Vec<Track>,
}

impl PathItem {
    pub fn publishing(&self) -> bool {
        self.available.or(self.ready).unwrap_or(false)
    }

    /// The first track with a picture size: its codec, width, and height.
    pub fn video(&self) -> Option<(String, u32, u32)> {
        self.tracks2.iter().find_map(|track| {
            let props = track.codec_props.as_ref()?;
            match (props.width, props.height) {
                (Some(width), Some(height)) if width > 0 && height > 0 => {
                    Some((track.codec.clone().unwrap_or_default(), width, height))
                }
                _ => None,
            }
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Track {
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default, rename = "codecProps")]
    pub codec_props: Option<CodecProps>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CodecProps {
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

/// The call failed, timed out, or the answer was not the expected one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreachable;

/// Made at random for each [`MediaApi`] and held only in memory. The control API config
/// endpoints can set a path's `runOnInit` command, so a call without it must never pass.
#[derive(Clone)]
pub struct ApiSecret(Arc<str>);

impl ApiSecret {
    fn generate() -> ApiSecret {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).expect("the OS random source");
        ApiSecret(hex::encode(bytes).into())
    }

    /// Whether `presented` is this secret, compared in constant time.
    pub fn admits(&self, presented: &str) -> bool {
        self.0.as_bytes().ct_eq(presented.as_bytes()).into()
    }

    #[cfg(test)]
    pub(crate) fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiSecret(..)")
    }
}

#[derive(Clone)]
pub struct MediaApi {
    base: String,
    secret: ApiSecret,
    http: Client<HttpConnector, Empty<Bytes>>,
}

impl MediaApi {
    /// `base` is `http://127.0.0.1:<port>`. The client makes its own secret.
    pub fn new(base: String) -> MediaApi {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CALL_TIMEOUT));
        MediaApi {
            base,
            secret: ApiSecret::generate(),
            http: Client::builder(TokioExecutor::new()).build(connector),
        }
    }

    /// The secret this client sends, for the hook to compare.
    pub fn secret(&self) -> &ApiSecret {
        &self.secret
    }

    pub async fn paths(&self) -> Result<PathList, Unreachable> {
        let (status, body) = self.call("GET", "/v3/paths/list?itemsPerPage=1000").await?;
        if status != 200 {
            return Err(Unreachable);
        }
        serde_json::from_slice(&body).map_err(|_| Unreachable)
    }

    /// Ends one reader session. A session MediaMTX no longer has counts as ended.
    pub async fn kick(&self, protocol: ReaderProtocol, id: &str) -> Result<(), Unreachable> {
        if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Ok(());
        }
        let route = format!("/v3/{}/sessions/kick/{id}", protocol.api_name());
        match self.call("POST", &route).await? {
            (200..=299 | 404, _) => Ok(()),
            _ => Err(Unreachable),
        }
    }

    async fn call(&self, method: &str, route: &str) -> Result<(u16, Bytes), Unreachable> {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(format!("{}{route}", self.base))
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {}", self.secret.0),
            )
            .body(Empty::new())
            .map_err(|_| Unreachable)?;
        let call = async {
            let response = self.http.request(request).await.map_err(|_| Unreachable)?;
            let status = response.status().as_u16();
            let body = response
                .into_body()
                .collect()
                .await
                .map_err(|_| Unreachable)?
                .to_bytes();
            Ok((status, body))
        };
        tokio::time::timeout(CALL_TIMEOUT, call)
            .await
            .map_err(|_| Unreachable)?
    }
}

/// How a reader plays, as MediaMTX names its session kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReaderProtocol {
    Webrtc,
    Rtsp,
    Rtsps,
}

impl ReaderProtocol {
    pub fn parse(text: &str) -> Option<ReaderProtocol> {
        match text {
            "webrtc" => Some(ReaderProtocol::Webrtc),
            "rtsp" => Some(ReaderProtocol::Rtsp),
            "rtsps" => Some(ReaderProtocol::Rtsps),
            _ => None,
        }
    }

    fn api_name(self) -> &'static str {
        match self {
            ReaderProtocol::Webrtc => "webrtc",
            ReaderProtocol::Rtsp => "rtsp",
            ReaderProtocol::Rtsps => "rtsps",
        }
    }
}
