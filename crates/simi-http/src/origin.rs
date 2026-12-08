//! The session cookie rides on every request the browser sends to the GCS,
//! including ones a foreign page triggers. Browsers always send `Origin` on
//! writes and WebSocket handshakes, so a request that names an origin other
//! than the GCS itself is refused before it reaches auth. Why a request
//! without `Origin` may pass is on [`Authenticator`](crate::Authenticator).

use axum::http::uri::Authority;
use axum::http::{HeaderMap, Request, header};

/// False when the request must be refused with 403 `origin_mismatch`: a
/// write (POST, PUT, PATCH, DELETE) or a WebSocket upgrade whose `Origin` is
/// not `http://<host>` or `https://<host>`. The host is the `Host` header,
/// or the URI authority when there is none (HTTP/2). `X-Forwarded-Host` is
/// ignored. A request without `Origin` did not come from a browser page and
/// passes.
pub fn origin_allowed<B>(request: &Request<B>) -> bool {
    let headers = request.headers();
    if request.method().is_safe() && !is_websocket_upgrade(headers) {
        return true;
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let host = match headers.get(header::HOST) {
        Some(host) => host.to_str().ok(),
        None => request.uri().authority().map(Authority::as_str),
    };
    let (Ok(origin), Some(host)) = (origin.to_str(), host) else {
        return false;
    };
    let origin_host = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    origin_host.is_some_and(|origin_host| origin_host.eq_ignore_ascii_case(host))
}

pub(crate) fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}
