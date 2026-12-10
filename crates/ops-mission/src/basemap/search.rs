//! Place search through the V-World search API 2.0: places first, then road addresses.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;

use crate::vworld::client::{ApiKey, FetchError, VworldClient, encode};

pub const MAX_QUERY_CHARS: usize = 100;
/// Hits of each kind.
pub const PAGE_SIZE: u32 = 10;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ANSWER_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchKind {
    Place,
    Address,
}

impl SearchKind {
    fn query(self) -> &'static str {
        match self {
            SearchKind::Place => "type=place",
            SearchKind::Address => "type=address&category=road",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SearchHit {
    pub kind: SearchKind,
    /// The place's name, or the road address.
    pub title: String,
    /// The road address of a place, or the parcel address of an address.
    pub address: Option<String>,
    pub lon: f64,
    pub lat: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SearchResults {
    /// Places first, then addresses, each in V-World's order.
    pub hits: Vec<SearchHit>,
}

/// The trimmed query, if it is 1 to [`MAX_QUERY_CHARS`] characters with no control character.
pub fn check_query(query: &str) -> Option<&str> {
    let query = query.trim();
    (!query.is_empty()
        && query.chars().count() <= MAX_QUERY_CHARS
        && !query.chars().any(char::is_control))
    .then_some(query)
}

pub(super) async fn search(
    client: &VworldClient,
    key: &ApiKey,
    query: &str,
) -> Result<SearchResults, FetchError> {
    let mut hits = Vec::new();
    for kind in [SearchKind::Place, SearchKind::Address] {
        let path = format!(
            "/req/search?service=search&request=search&version=2.0&crs=EPSG:4326&size={PAGE_SIZE}\
             &page=1&format=json&errorformat=json&{}&query={}&key={}",
            kind.query(),
            encode(query),
            encode(key.expose()),
        );
        let answer = client
            .get(&path, TIMEOUT, MAX_ANSWER_BYTES, "search")
            .await?;
        hits.extend(parse(kind, &answer.body)?);
    }
    Ok(SearchResults { hits })
}

pub(super) fn parse(kind: SearchKind, body: &[u8]) -> Result<Vec<SearchHit>, FetchError> {
    let reply: Value = serde_json::from_slice(body).map_err(|_| FetchError::Malformed)?;
    let response = reply.get("response").ok_or(FetchError::Malformed)?;
    match response.get("status").and_then(Value::as_str) {
        Some("OK") => {}
        Some("NOT_FOUND") => return Ok(Vec::new()),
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
    let items = response
        .pointer("/result/items")
        .and_then(Value::as_array)
        .ok_or(FetchError::Malformed)?;
    items.iter().map(|item| hit(kind, item)).collect()
}

fn hit(kind: SearchKind, item: &Value) -> Result<SearchHit, FetchError> {
    let text = |pointer: &str| {
        item.pointer(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let coordinate = |pointer: &str| {
        match item.pointer(pointer) {
            Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
            Some(Value::Number(number)) => number.as_f64(),
            _ => None,
        }
        .filter(|value| value.is_finite())
    };
    let (Some(lon), Some(lat)) = (coordinate("/point/x"), coordinate("/point/y")) else {
        return Err(FetchError::Malformed);
    };
    let (title, address) = match kind {
        SearchKind::Place => (
            text("/title"),
            text("/address/road").or(text("/address/parcel")),
        ),
        SearchKind::Address => (text("/address/road"), text("/address/parcel")),
    };
    Ok(SearchHit {
        kind,
        title: title.ok_or(FetchError::Malformed)?,
        address,
        lon,
        lat,
    })
}
