//! The V-World 2D data API 2.0 `GetFeature` client: one layer, one box of at most
//! [`MAX_BOX_M2`], every page of [`PAGE_SIZE`]. The key goes only into the request URL; errors
//! and log lines name what went wrong by kind, never the URL.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::header::RETRY_AFTER;
use axum::http::{Request, StatusCode};
use http_body_util::{BodyExt, Empty, Limited};
use hyper_util::client::legacy::connect::HttpConnector;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use super::Bbox;

/// V-World's limit on one request's box.
pub const MAX_BOX_M2: f64 = 2_000_000.0;
pub const PAGE_SIZE: u32 = 1000;
/// A box needing more pages than this is refused, so a wrong `total` cannot loop for ever.
pub const MAX_PAGES_PER_BOX: u32 = 100;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// One page of 1000 building outlines is a few megabytes.
const MAX_PAGE_BYTES: usize = 32 << 20;
const M_PER_DEG: f64 = 111_320.0;

/// The V-World key. Its `Debug` never shows it.
#[derive(Clone)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(key: String) -> ApiKey {
        ApiKey(key)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(..)")
    }
}

/// Why a fetch failed. Carries no part of the request URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum FetchError {
    /// No V-World key is stored.
    NoKey,
    /// V-World refused the key.
    KeyRejected,
    /// V-World could not be reached in time.
    Unreachable,
    /// V-World answered with this HTTP status.
    HttpStatus { status: u16 },
    /// V-World answered `ERROR` with this code.
    Refused { code: String },
    /// The answer was not a `GetFeature` reply, or a feature had no usable geometry.
    Malformed,
    /// A box needs more than [`MAX_PAGES_PER_BOX`] pages.
    TooManyFeatures,
    /// Every box of a blocking airspace layer answered `NOT_FOUND`, and no answer has confirmed
    /// the layer ID.
    UnconfirmedNotFound,
}

impl FetchError {
    /// The next layer would fail the same way.
    pub fn ends_job(&self) -> bool {
        matches!(
            self,
            FetchError::NoKey | FetchError::KeyRejected | FetchError::Unreachable
        )
    }
}

/// One feature as V-World sent it.
#[derive(Debug, Clone, PartialEq)]
pub struct Feature {
    /// The GeoJSON `id`, or a hash of the geometry and properties when there is none.
    pub feature_id: String,
    /// GeoJSON geometry text, EPSG:4326.
    pub geometry: String,
    /// The properties object text, as received.
    pub properties: String,
    pub bbox: Bbox,
}

/// One `GetFeature` answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Found(Page),
    /// The layer has nothing in the box. An unknown layer ID is `ERROR` `INVALID_RANGE`.
    NotFound,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// `record.total`: features in the whole box.
    pub total: u64,
    pub features: Vec<Feature>,
}

/// How a box fetch ended.
#[derive(Debug, Clone, PartialEq)]
pub enum BoxFetch {
    /// Every feature V-World counted arrived.
    Complete,
    /// The first page answered `NOT_FOUND`.
    NotFound,
    /// A page brought no feature new to this box before every counted feature arrived.
    Short,
    /// Cancelled between pages. What arrived is kept.
    Cancelled,
}

/// A `Retry-After` of whole seconds, saturating at [`u64::MAX`] when the number is too large
/// for it. A sign, a fraction, an HTTP date or any other text is not read.
pub(crate) fn parse_retry_after(text: &str) -> Option<Duration> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(Duration::from_secs(text.parse().unwrap_or(u64::MAX)))
}

/// One `200 OK` answer.
pub(crate) struct Answer {
    pub body: Bytes,
}

/// A failed GET. `retry_after` is the delay a refusal asked for in seconds, see
/// [`parse_retry_after`].
#[derive(Debug)]
pub(crate) struct Failed {
    pub error: FetchError,
    pub retry_after: Option<Duration>,
}

impl From<FetchError> for Failed {
    fn from(error: FetchError) -> Self {
        Failed {
            error,
            retry_after: None,
        }
    }
}

type Client =
    hyper_util::client::legacy::Client<hyper_rustls::HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// Cheap to clone. Never follows redirects, which would carry the key elsewhere.
#[derive(Clone)]
pub struct VworldClient {
    base: String,
    http: Client,
}

impl VworldClient {
    /// `base` is `https://api.vworld.kr` outside tests.
    pub fn new(base: &str) -> VworldClient {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        connector.enforce_http(false);
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_native_roots()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "no OS root certificates; V-World fetches will fail");
                hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(
                    rustls::ClientConfig::builder()
                        .with_root_certificates(rustls::RootCertStore::empty())
                        .with_no_client_auth(),
                )
            })
            .https_or_http()
            .enable_http1()
            .wrap_connector(connector);
        VworldClient {
            base: base.trim_end_matches('/').to_owned(),
            http: hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(https),
        }
    }

    /// One page of `layer` in `bbox`, from 1.
    pub async fn page(
        &self,
        key: &ApiKey,
        layer: &str,
        bbox: Bbox,
        page: u32,
    ) -> Result<Reply, FetchError> {
        let filter = format!(
            "BOX({},{},{},{})",
            bbox.west, bbox.south, bbox.east, bbox.north
        );
        let query = [
            ("service", "data"),
            ("version", "2.0"),
            ("request", "GetFeature"),
            ("data", layer),
            ("key", &key.0),
            ("domain", "localhost"),
            ("format", "json"),
            ("size", &PAGE_SIZE.to_string()),
            ("page", &page.to_string()),
            ("geometry", "true"),
            ("attribute", "true"),
            ("crs", "EPSG:4326"),
            ("geomFilter", &filter),
        ]
        .iter()
        .map(|(name, value)| format!("{name}={}", encode(value)))
        .collect::<Vec<_>>()
        .join("&");
        let answer = self
            .get(
                &format!("/req/data?{query}"),
                REQUEST_TIMEOUT,
                MAX_PAGE_BYTES,
                layer,
            )
            .await?;
        parse_page(&answer.body)
    }

    /// One GET of `path_and_query` under the base, at most `max_bytes` long and done within
    /// `timeout`. `what` names the request in log lines, which never carry the URL.
    pub(crate) async fn get(
        &self,
        path_and_query: &str,
        timeout: Duration,
        max_bytes: usize,
        what: &str,
    ) -> Result<Answer, FetchError> {
        self.get_or_wait(path_and_query, timeout, max_bytes, what)
            .await
            .map_err(|failed| failed.error)
    }

    /// [`Self::get`], keeping the `Retry-After` seconds of a refusal that sent one.
    pub(crate) async fn get_or_wait(
        &self,
        path_and_query: &str,
        timeout: Duration,
        max_bytes: usize,
        what: &str,
    ) -> Result<Answer, Failed> {
        let request = Request::get(format!("{}{path_and_query}", self.base))
            .body(Empty::new())
            .map_err(|_| Failed::from(FetchError::Malformed))?;
        tokio::time::timeout(timeout, async {
            let response = self.http.request(request).await.map_err(|error| {
                tracing::warn!(
                    connect = error.is_connect(),
                    what,
                    "a V-World answer did not arrive"
                );
                FetchError::Unreachable
            })?;
            match response.status() {
                StatusCode::OK => {}
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    return Err(FetchError::KeyRejected.into());
                }
                status => {
                    let retry_after = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(parse_retry_after);
                    return Err(Failed {
                        error: FetchError::HttpStatus {
                            status: status.as_u16(),
                        },
                        retry_after,
                    });
                }
            }
            let body = Limited::new(response.into_body(), max_bytes)
                .collect()
                .await
                .map(http_body_util::Collected::to_bytes)
                .map_err(|_| FetchError::Unreachable)?;
            Ok(Answer { body })
        })
        .await
        .map_err(|_| {
            tracing::warn!(what, "a V-World answer timed out");
            Failed::from(FetchError::Unreachable)
        })?
    }

    /// Every feature of `layer` in `bbox` into `into`, keyed by feature ID. Pages on until the
    /// distinct features of this box reach `total`, whatever page size V-World used, so a
    /// repeated page cannot pass for the rest of the box. Stops between pages when `cancel`
    /// is set.
    pub async fn fetch_box(
        &self,
        key: &ApiKey,
        layer: &str,
        bbox: Bbox,
        cancel: &AtomicBool,
        into: &mut BTreeMap<String, Feature>,
    ) -> Result<BoxFetch, FetchError> {
        let mut seen = BTreeSet::new();
        let mut total = 0u64;
        for page in 1..=MAX_PAGES_PER_BOX {
            if cancel.load(Ordering::Relaxed) {
                return Ok(BoxFetch::Cancelled);
            }
            let features = match self.page(key, layer, bbox, page).await? {
                Reply::NotFound if page == 1 => return Ok(BoxFetch::NotFound),
                Reply::NotFound => Vec::new(),
                Reply::Found(found) => {
                    total = total.max(found.total);
                    found.features
                }
            };
            let mut fresh = 0usize;
            for feature in features {
                if seen.insert(feature.feature_id.clone()) {
                    fresh += 1;
                }
                into.entry(feature.feature_id.clone()).or_insert(feature);
            }
            if seen.len() as u64 >= total {
                return Ok(BoxFetch::Complete);
            }
            if fresh == 0 {
                return Ok(BoxFetch::Short);
            }
        }
        Err(FetchError::TooManyFeatures)
    }
}

/// `bbox` cut into a grid of boxes of at most [`MAX_BOX_M2`] each, row by row from the south.
pub fn split_box(bbox: Bbox) -> Vec<Bbox> {
    let side_m = MAX_BOX_M2.sqrt() * 0.999;
    let (width_m, height_m) = size_m(bbox);
    let count = |metres: f64| {
        // Regions are at most 100 km², so a few dozen boxes a side at most.
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = (metres / side_m).ceil().max(1.0) as u32;
        n
    };
    let (cols, rows) = (count(width_m), count(height_m));
    let lon = |i: u32| bbox.west + (bbox.east - bbox.west) * f64::from(i) / f64::from(cols);
    let lat = |j: u32| bbox.south + (bbox.north - bbox.south) * f64::from(j) / f64::from(rows);
    let mut boxes = Vec::new();
    for j in 0..rows {
        for i in 0..cols {
            boxes.push(Bbox {
                west: lon(i),
                south: lat(j),
                east: if i + 1 == cols { bbox.east } else { lon(i + 1) },
                north: if j + 1 == rows {
                    bbox.north
                } else {
                    lat(j + 1)
                },
            });
        }
    }
    boxes
}

/// A box's ground area, measured as [`split_box`] measures it.
pub fn area_m2(bbox: Bbox) -> f64 {
    let (width_m, height_m) = size_m(bbox);
    width_m * height_m
}

/// Width at the latitude nearest the equator, where a degree is widest, and height.
fn size_m(bbox: Bbox) -> (f64, f64) {
    let widest = if bbox.south <= 0.0 && bbox.north >= 0.0 {
        0.0
    } else {
        bbox.south.abs().min(bbox.north.abs())
    };
    (
        (bbox.east - bbox.west) * M_PER_DEG * widest.to_radians().cos(),
        (bbox.north - bbox.south) * M_PER_DEG,
    )
}

pub(super) fn parse_page(body: &[u8]) -> Result<Reply, FetchError> {
    let reply: Value = serde_json::from_slice(body).map_err(|_| FetchError::Malformed)?;
    let response = reply.get("response").ok_or(FetchError::Malformed)?;
    match response.get("status").and_then(Value::as_str) {
        Some("OK") => {}
        Some("NOT_FOUND") => return Ok(Reply::NotFound),
        Some("ERROR") => {
            let code: String = response
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .take(64)
                .collect();
            return Err(if code.to_ascii_uppercase().contains("KEY") {
                FetchError::KeyRejected
            } else {
                FetchError::Refused { code }
            });
        }
        _ => return Err(FetchError::Malformed),
    }
    let total = match response.pointer("/record/total") {
        Some(Value::String(text)) => text.parse().map_err(|_| FetchError::Malformed)?,
        Some(Value::Number(number)) => number.as_u64().ok_or(FetchError::Malformed)?,
        _ => return Err(FetchError::Malformed),
    };
    let features = response
        .pointer("/result/featureCollection/features")
        .and_then(Value::as_array)
        .ok_or(FetchError::Malformed)?
        .iter()
        .map(parse_feature)
        .collect::<Result<_, _>>()?;
    Ok(Reply::Found(Page { total, features }))
}

fn parse_feature(raw: &Value) -> Result<Feature, FetchError> {
    let geometry = raw.get("geometry").ok_or(FetchError::Malformed)?;
    if !geometry.get("type").is_some_and(Value::is_string) {
        return Err(FetchError::Malformed);
    }
    let bbox = geometry
        .get("coordinates")
        .and_then(coordinates_bbox)
        .ok_or(FetchError::Malformed)?;
    let properties = match raw.get("properties") {
        None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
        Some(object @ Value::Object(_)) => object.clone(),
        Some(_) => return Err(FetchError::Malformed),
    };
    let geometry = geometry.to_string();
    let properties = properties.to_string();
    let feature_id = match raw.get("id") {
        Some(Value::String(id)) if !id.is_empty() => id.clone(),
        Some(Value::Number(id)) => id.to_string(),
        _ => {
            let mut hash = Sha256::new();
            hash.update(geometry.as_bytes());
            hash.update([0]);
            hash.update(properties.as_bytes());
            format!("sha256:{}", hex::encode(hash.finalize()))
        }
    };
    Ok(Feature {
        feature_id,
        geometry,
        properties,
        bbox,
    })
}

/// The box around every position in a GeoJSON `coordinates` value.
fn coordinates_bbox(coordinates: &Value) -> Option<Bbox> {
    fn walk(value: &Value, bbox: &mut Option<Bbox>) -> bool {
        let Some(items) = value.as_array() else {
            return false;
        };
        if let [Value::Number(lon), Value::Number(lat), ..] = items.as_slice() {
            let (Some(lon), Some(lat)) = (lon.as_f64(), lat.as_f64()) else {
                return false;
            };
            let point = Bbox {
                west: lon,
                south: lat,
                east: lon,
                north: lat,
            };
            *bbox = Some(bbox.map_or(point, |b| b.union(point)));
            return true;
        }
        items.iter().all(|item| walk(item, bbox))
    }
    let mut bbox = None;
    walk(coordinates, &mut bbox).then_some(bbox).flatten()
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
pub(crate) fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
