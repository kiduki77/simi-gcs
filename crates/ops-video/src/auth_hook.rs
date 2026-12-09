//! The hook MediaMTX calls on every publish, read, and control API call (spec OPS-22). 204 lets
//! it through; any other answer refuses it. A control API call passes only from loopback with
//! the GCS's own [`ApiSecret`].
//!
//! Only this PC may call it, and never through a proxy. A read needs a read ticket, which the
//! video route gives to a logged-in operator: the session cookie is `HttpOnly` and scoped to
//! `/api`, so a browser cannot hand MediaMTX the session itself. Each read re-checks the session
//! behind the ticket, and when that session ends every reader it opened is kicked, since
//! MediaMTX never asks again during a session. A publish is RTSP only, from an address a video
//! address may be; a vehicle paired with a companion takes it only from that companion's
//! address.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use bytes::Bytes;
use ops_api::Sysid;
use serde::Deserialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, Authenticator, DomainError, Role, RouteSpec,
    Routes, SESSION_COOKIE,
};
use utoipa::ToSchema;

use crate::api::{ApiSecret, MediaApi, ReaderProtocol};
use crate::config::MEDIA_AUTH_ROUTE;
use crate::streams::vehicle_sysid;

/// MediaMTX sends a few hundred bytes. More is not MediaMTX.
pub const MAX_BODY_BYTES: usize = 16 * 1024;
/// Each reconnect opens a new reader session, so a ticket remembers this many.
pub const READERS_PER_TICKET: usize = 32;

const FORWARDING_HEADERS: [&str; 3] = ["forwarded", "x-forwarded-for", "x-real-ip"];

/// Where a video address may be: loopback, private, link-local, or IPv6 unique local. The video
/// settings and the publish check share it.
pub fn video_address_allowed(address: IpAddr) -> bool {
    match canonical(address) {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unicast_link_local() || v6.is_unique_local(),
    }
}

/// An IPv4-mapped IPv6 address as the IPv4 address it is.
fn canonical(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    }
}

/// Who may publish a vehicle's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publisher {
    /// No companion is paired: the address rule alone decides.
    NoCompanion,
    /// Only this companion address.
    Companion(IpAddr),
    /// A companion is paired but its address does not read; nobody publishes.
    Unknown,
}

/// The registry's answer, supplied by the assembly.
pub trait PairedPublishers: Send + Sync + 'static {
    fn publisher(&self, sysid: Sysid) -> Publisher;
}

/// What MediaMTX sends (`authMethod: http`).
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(default)]
pub struct MediaAuthRequest {
    pub ip: String,
    pub user: String,
    pub password: String,
    /// The bearer token of a WHEP request.
    pub token: String,
    pub action: String,
    pub path: String,
    pub protocol: String,
    /// The reader session id. MediaMTX sends null for a control API call and for the check WHEP
    /// makes before its session exists; both read as empty.
    #[serde(deserialize_with = "null_as_empty")]
    pub id: String,
}

fn null_as_empty<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Option::<String>::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// Why the hook refused. 401 is a credential problem, 403 a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaAuthRefused {
    HookLocalOnly,
    RequestInvalid,
    InternalAction,
    UnsupportedAction,
    PathNotVehicle,
    PublisherProtocolNotAllowed,
    PublisherAddressNotAllowed,
    PublisherHostUnresolved,
    PublisherAddressMismatch,
    ReaderAddressNotAllowed,
    SessionMissing,
    SessionInvalid,
    AccountForbidden,
    PasswordChangeRequired,
    AccountStorageUnavailable,
}

impl DomainError for MediaAuthRefused {
    fn code(&self) -> &'static str {
        match self {
            Self::HookLocalOnly => "media_auth_hook_local_only",
            Self::RequestInvalid => "media_auth_request_invalid",
            Self::InternalAction => "internal_action",
            Self::UnsupportedAction => "unsupported_action",
            Self::PathNotVehicle => "path_not_vehicle",
            Self::PublisherProtocolNotAllowed => "publisher_protocol_not_allowed",
            Self::PublisherAddressNotAllowed => "publisher_address_not_allowed",
            Self::PublisherHostUnresolved => "publisher_host_unresolved",
            Self::PublisherAddressMismatch => "publisher_address_mismatch",
            Self::ReaderAddressNotAllowed => "reader_address_not_allowed",
            Self::SessionMissing => "session_missing",
            Self::SessionInvalid => "session_invalid",
            Self::AccountForbidden => "account_forbidden",
            Self::PasswordChangeRequired => "password_change_required",
            Self::AccountStorageUnavailable => "account_storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::RequestInvalid => StatusCode::BAD_REQUEST,
            Self::SessionMissing | Self::SessionInvalid => StatusCode::UNAUTHORIZED,
            _ => StatusCode::FORBIDDEN,
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "media_server_auth_authorize_media_request_media_auth_hook_local_only",
            "media_server_auth_authorize_media_request_media_auth_request_invalid",
            "media_server_auth_authorize_media_request_media_auth_request_invalid_2",
            "media_server_auth_authorize_media_request_media_auth_request_invalid_3",
            "media_server_auth_decide_internal_action",
            "media_server_auth_decide_path_not_vehicle",
            "media_server_auth_decide_publish_publisher_address_mismatch",
            "media_server_auth_decide_publish_publisher_address_not_allowed",
            "media_server_auth_decide_publish_publisher_host_unresolved",
            "media_server_auth_decide_publish_publisher_protocol_not_allowed",
            "media_server_auth_decide_read_account_forbidden",
            "media_server_auth_decide_read_account_storage_unavailable",
            "media_server_auth_decide_read_account_storage_unavailable_2",
            "media_server_auth_decide_read_password_change_required",
            "media_server_auth_decide_read_reader_address_not_allowed",
            "media_server_auth_decide_read_session_invalid",
            "media_server_auth_decide_read_session_missing",
            "media_server_auth_decide_unsupported_action",
        ]
    }
}

/// The read tickets handed out, each standing for one session.
#[derive(Clone)]
pub struct Tickets {
    inner: Arc<Mutex<Book>>,
    authenticator: Arc<dyn Authenticator>,
    api: MediaApi,
}

#[derive(Default)]
struct Book {
    by_ticket: HashMap<String, Viewer>,
    by_session: HashMap<String, String>,
}

struct Viewer {
    session: String,
    readers: Vec<(ReaderProtocol, String)>,
}

impl Tickets {
    pub fn new(authenticator: Arc<dyn Authenticator>, api: MediaApi) -> Tickets {
        Tickets {
            inner: Arc::default(),
            authenticator,
            api,
        }
    }

    /// The read ticket for the session `headers` carry, the same one each time. `None` when
    /// they carry no session cookie.
    pub fn issue(&self, actor: &Actor, headers: &HeaderMap) -> Option<String> {
        let session = session_cookie(headers)?;
        let ticket = {
            let mut book = self.inner.lock().expect("ticket book");
            if let Some(ticket) = book.by_session.get(&session) {
                return Some(ticket.clone());
            }
            let ticket = new_ticket();
            book.by_session.insert(session.clone(), ticket.clone());
            book.by_ticket.insert(
                ticket.clone(),
                Viewer {
                    session: session.clone(),
                    readers: Vec::new(),
                },
            );
            ticket
        };
        let ended = self
            .authenticator
            .session_ended(actor, &cookie_headers(&session));
        let tickets = self.clone();
        let watched = ticket.clone();
        tokio::spawn(async move {
            ended.await;
            tickets.end(&watched).await;
        });
        Some(ticket)
    }

    async fn end(&self, ticket: &str) {
        let viewer = {
            let mut book = self.inner.lock().expect("ticket book");
            let viewer = book.by_ticket.remove(ticket);
            if let Some(viewer) = &viewer {
                book.by_session.remove(&viewer.session);
            }
            viewer
        };
        for (protocol, id) in viewer.map(|viewer| viewer.readers).unwrap_or_default() {
            if self.api.kick(protocol, &id).await.is_err() {
                tracing::warn!(id, "video reader not kicked after its session ended");
            }
        }
    }

    fn session_of(&self, ticket: &str) -> Option<String> {
        let book = self.inner.lock().expect("ticket book");
        book.by_ticket
            .get(ticket)
            .map(|viewer| viewer.session.clone())
    }

    fn remember_reader(&self, ticket: &str, protocol: ReaderProtocol, id: &str) {
        let mut book = self.inner.lock().expect("ticket book");
        if let Some(viewer) = book.by_ticket.get_mut(ticket) {
            viewer.readers.retain(|(_, known)| known != id);
            viewer.readers.push((protocol, id.to_owned()));
            if viewer.readers.len() > READERS_PER_TICKET {
                viewer.readers.remove(0);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn readers(&self, ticket: &str) -> Vec<String> {
        let book = self.inner.lock().expect("ticket book");
        book.by_ticket
            .get(ticket)
            .map(|viewer| viewer.readers.iter().map(|(_, id)| id.clone()).collect())
            .unwrap_or_default()
    }
}

fn new_ticket() -> String {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).expect("the OS random source");
    hex::encode(bytes)
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (name == SESSION_COOKIE && !value.is_empty()).then(|| value.to_owned())
        })
}

fn cookie_headers(session: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&format!("{SESSION_COOKIE}={session}")) {
        headers.insert(header::COOKIE, value);
    }
    headers
}

/// What the hook needs.
#[derive(Clone)]
pub struct Hook {
    pub tickets: Tickets,
    pub publishers: Arc<dyn PairedPublishers>,
    /// What the GCS's own control API calls carry.
    pub api_secret: ApiSecret,
}

impl Hook {
    pub async fn decide(&self, request: &MediaAuthRequest) -> Result<(), MediaAuthRefused> {
        let address = request
            .ip
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .ok()
            .map(canonical);
        match request.action.as_str() {
            "api"
                if address.is_some_and(|address| address.is_loopback())
                    && self.api_secret.admits(&request.token) =>
            {
                return Ok(());
            }
            "api" | "metrics" | "pprof" => return Err(MediaAuthRefused::InternalAction),
            "publish" | "read" => {}
            _ => return Err(MediaAuthRefused::UnsupportedAction),
        }
        let sysid = vehicle_sysid(&request.path).ok_or(MediaAuthRefused::PathNotVehicle)?;
        if request.action == "publish" {
            self.decide_publish(request, sysid, address)
        } else {
            self.decide_read(request, address).await
        }
    }

    fn decide_publish(
        &self,
        request: &MediaAuthRequest,
        sysid: Sysid,
        address: Option<IpAddr>,
    ) -> Result<(), MediaAuthRefused> {
        // WHIP would let a browser take over a vehicle's path.
        if !matches!(request.protocol.as_str(), "rtsp" | "rtsps") {
            return Err(MediaAuthRefused::PublisherProtocolNotAllowed);
        }
        let address = address
            .filter(|address| video_address_allowed(*address))
            .ok_or(MediaAuthRefused::PublisherAddressNotAllowed)?;
        match self.publishers.publisher(sysid) {
            Publisher::NoCompanion => Ok(()),
            Publisher::Companion(expected) if canonical(expected) == address => Ok(()),
            Publisher::Companion(_) => {
                tracing::warn!(sysid = sysid.get(), %address, "video publish from an address that is not the paired companion");
                Err(MediaAuthRefused::PublisherAddressMismatch)
            }
            Publisher::Unknown => Err(MediaAuthRefused::PublisherHostUnresolved),
        }
    }

    async fn decide_read(
        &self,
        request: &MediaAuthRequest,
        address: Option<IpAddr>,
    ) -> Result<(), MediaAuthRefused> {
        if !address.is_some_and(video_address_allowed) {
            return Err(MediaAuthRefused::ReaderAddressNotAllowed);
        }
        let ticket = if request.token.is_empty() {
            request.password.trim()
        } else {
            request.token.trim()
        };
        if ticket.is_empty() {
            return Err(MediaAuthRefused::SessionMissing);
        }
        let session = self
            .tickets
            .session_of(ticket)
            .ok_or(MediaAuthRefused::SessionInvalid)?;
        match self
            .tickets
            .authenticator
            .identify(&cookie_headers(&session))
            .await
        {
            Ok(Some(Actor::User { role, .. })) if role >= Role::Operator => {}
            Ok(Some(_)) => return Err(MediaAuthRefused::AccountForbidden),
            Ok(None) => return Err(MediaAuthRefused::SessionInvalid),
            Err(error) if error.code() == "password_change_required" => {
                return Err(MediaAuthRefused::PasswordChangeRequired);
            }
            Err(error) if error.status() == StatusCode::UNAUTHORIZED => {
                return Err(MediaAuthRefused::SessionInvalid);
            }
            Err(_) => return Err(MediaAuthRefused::AccountStorageUnavailable),
        }
        if let (Some(protocol), false) = (
            ReaderProtocol::parse(&request.protocol),
            request.id.is_empty(),
        ) {
            self.tickets.remember_reader(ticket, protocol, &request.id);
        }
        Ok(())
    }
}

/// Whether the hook's caller is this PC itself, not through a proxy.
fn caller_admitted(peer: SocketAddr, headers: &HeaderMap) -> bool {
    !FORWARDING_HEADERS
        .iter()
        .any(|name| headers.contains_key(*name))
        && canonical(peer.ip()).is_loopback()
}

/// Decides one MediaMTX publish or read. 204 lets it through.
#[utoipa::path(
    post,
    path = MEDIA_AUTH_ROUTE,
    request_body = MediaAuthRequest,
    responses(
        (status = 204, description = "Allowed"),
        (status = 401, body = simi_http::ErrorEnvelope),
        (status = 403, body = simi_http::ErrorEnvelope),
    )
)]
async fn media_auth(
    State(hook): State<Hook>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    if !caller_admitted(peer, &headers) {
        return Err(MediaAuthRefused::HookLocalOnly.into());
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(MediaAuthRefused::RequestInvalid.into());
    }
    let Json(request) = Json::<MediaAuthRequest>::from_bytes(&body)
        .map_err(|_| MediaAuthRefused::RequestInvalid)?;
    match hook.decide(&request).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(refused) => {
            tracing::info!(
                code = refused.code(),
                action = request.action.get(..16).unwrap_or(&request.action),
                path = request.path.get(..64).unwrap_or(&request.path),
                "video request refused"
            );
            Err(refused.into())
        }
    }
}

pub fn routes(hook: Hook) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(media_auth),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited("MediaMTX asks on every play; refusals are logged"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(hook)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::fake::{FakeMediaMtx, FakeSessions, cookie_header, loopback, operator_actor};

    struct Fixed(Publisher);

    impl PairedPublishers for Fixed {
        fn publisher(&self, _: Sysid) -> Publisher {
            self.0
        }
    }

    async fn hook(publisher: Publisher) -> (Hook, FakeSessions, FakeMediaMtx) {
        let sessions = FakeSessions::default();
        let mediamtx = FakeMediaMtx::default();
        let (api, _) = mediamtx.serve().await;
        let hook = Hook {
            api_secret: api.secret().clone(),
            tickets: Tickets::new(Arc::new(sessions.clone()), api),
            publishers: Arc::new(Fixed(publisher)),
        };
        (hook, sessions, mediamtx)
    }

    fn request(action: &str, path: &str, protocol: &str, ip: &str) -> MediaAuthRequest {
        MediaAuthRequest {
            action: action.to_owned(),
            path: path.to_owned(),
            protocol: protocol.to_owned(),
            ip: ip.to_owned(),
            ..MediaAuthRequest::default()
        }
    }

    #[tokio::test]
    async fn a_publish_is_rtsp_to_a_vehicle_path_from_a_video_address() {
        let (open, _, _) = hook(Publisher::NoCompanion).await;
        let publish = |path: &str, protocol: &str, ip: &str| request("publish", path, protocol, ip);
        assert_eq!(
            open.decide(&publish("vehicle-3", "rtsp", "127.0.0.1"))
                .await,
            Ok(())
        );
        assert_eq!(
            open.decide(&publish("vehicle-3", "rtsps", "::ffff:192.168.0.9"))
                .await,
            Ok(())
        );
        for (request, refused) in [
            (
                publish("vehicle-3", "webrtc", "127.0.0.1"),
                MediaAuthRefused::PublisherProtocolNotAllowed,
            ),
            (
                publish("vehicle-3", "rtsp", "8.8.8.8"),
                MediaAuthRefused::PublisherAddressNotAllowed,
            ),
            (
                publish("vehicle-3", "rtsp", "not an address"),
                MediaAuthRefused::PublisherAddressNotAllowed,
            ),
            (
                publish("camera", "rtsp", "127.0.0.1"),
                MediaAuthRefused::PathNotVehicle,
            ),
            (
                request("api", "", "", "127.0.0.1"),
                MediaAuthRefused::InternalAction,
            ),
            (
                request("playback", "vehicle-3", "", "127.0.0.1"),
                MediaAuthRefused::UnsupportedAction,
            ),
        ] {
            assert_eq!(open.decide(&request).await, Err(refused), "{request:?}");
        }
    }

    fn api_call(token: &str, ip: &str) -> MediaAuthRequest {
        MediaAuthRequest {
            token: token.to_owned(),
            ..request("api", "", "", ip)
        }
    }

    #[tokio::test]
    async fn api_requires_secret() {
        let (hook, _, _) = hook(Publisher::NoCompanion).await;
        let secret = hook.api_secret.text().to_owned();
        assert_eq!(hook.decide(&api_call(&secret, "127.0.0.1")).await, Ok(()));
        assert_eq!(hook.decide(&api_call(&secret, "::1")).await, Ok(()));
    }

    /// The body MediaMTX 1.22.1 posts for a control API call: no path or protocol, and a null id.
    fn mediamtx_api_body(token: &str) -> Bytes {
        Bytes::from(
            serde_json::json!({
                "ip": "127.0.0.1",
                "user": "",
                "password": "",
                "token": token,
                "action": "api",
                "path": "",
                "protocol": "",
                "id": null,
                "query": "itemsPerPage=1000",
                "userAgent": "Go-http-client/1.1",
            })
            .to_string(),
        )
    }

    #[tokio::test]
    async fn the_hook_route_admits_the_control_api_body_mediamtx_sends() {
        let (hook, _, _) = hook(Publisher::NoCompanion).await;
        let secret = hook.api_secret.text().to_owned();
        let ask = |body: Bytes| {
            media_auth(
                State(hook.clone()),
                ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000))),
                HeaderMap::new(),
                body,
            )
        };
        assert_eq!(
            ask(mediamtx_api_body(&secret)).await.ok(),
            Some(StatusCode::NO_CONTENT)
        );
        assert_eq!(
            ask(mediamtx_api_body("")).await.err().map(|e| e.status()),
            Some(StatusCode::FORBIDDEN)
        );
    }

    #[tokio::test]
    async fn api_without_secret_denied() {
        let (other, _, _) = hook(Publisher::NoCompanion).await;
        let wrong = other.api_secret.text().to_owned();
        let (hook, _, _) = hook(Publisher::NoCompanion).await;
        let secret = hook.api_secret.text().to_owned();
        for request in [
            api_call("", "127.0.0.1"),
            api_call(&wrong, "127.0.0.1"),
            api_call(&secret[..secret.len() - 1], "127.0.0.1"),
            api_call(&format!("{secret}0"), "127.0.0.1"),
            api_call(&secret, "192.168.0.9"),
            api_call(&secret, ""),
            MediaAuthRequest {
                password: secret.clone(),
                ..request("api", "", "", "127.0.0.1")
            },
            MediaAuthRequest {
                token: secret.clone(),
                ..request("metrics", "", "", "127.0.0.1")
            },
            MediaAuthRequest {
                token: secret.clone(),
                ..request("pprof", "", "", "127.0.0.1")
            },
        ] {
            assert_eq!(
                hook.decide(&request).await,
                Err(MediaAuthRefused::InternalAction),
                "{request:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_paired_vehicle_takes_video_only_from_its_companion() {
        let companion = "192.168.0.20".parse().unwrap();
        let (paired, _, _) = hook(Publisher::Companion(companion)).await;
        let from = |ip: &str| request("publish", "vehicle-3", "rtsp", ip);
        assert_eq!(paired.decide(&from("192.168.0.20")).await, Ok(()));
        assert_eq!(
            paired.decide(&from("192.168.0.21")).await,
            Err(MediaAuthRefused::PublisherAddressMismatch)
        );
        let (unknown, _, _) = hook(Publisher::Unknown).await;
        assert_eq!(
            unknown.decide(&from("192.168.0.20")).await,
            Err(MediaAuthRefused::PublisherHostUnresolved)
        );
    }

    #[tokio::test]
    async fn a_read_needs_the_ticket_of_a_live_operator_session() {
        let (hook, sessions, _) = hook(Publisher::NoCompanion).await;
        sessions.operator("good");
        sessions.must_change("stale");
        let good = hook
            .tickets
            .issue(&operator_actor(), &cookie_header("good"))
            .unwrap();
        assert_eq!(
            hook.tickets
                .issue(&operator_actor(), &cookie_header("good")),
            Some(good.clone()),
            "one ticket per session"
        );
        let stale = hook
            .tickets
            .issue(&operator_actor(), &cookie_header("stale"))
            .unwrap();
        assert_eq!(
            hook.tickets.issue(&operator_actor(), &HeaderMap::new()),
            None
        );

        let read = |token: &str, ip: &str| MediaAuthRequest {
            token: token.to_owned(),
            ..request("read", "vehicle-3", "webrtc", ip)
        };
        assert_eq!(hook.decide(&read(&good, "192.168.0.50")).await, Ok(()));
        for (request, refused) in [
            (read("", "127.0.0.1"), MediaAuthRefused::SessionMissing),
            (
                read("forged", "127.0.0.1"),
                MediaAuthRefused::SessionInvalid,
            ),
            (
                read(&good, "8.8.8.8"),
                MediaAuthRefused::ReaderAddressNotAllowed,
            ),
            (
                read(&stale, "127.0.0.1"),
                MediaAuthRefused::PasswordChangeRequired,
            ),
        ] {
            assert_eq!(hook.decide(&request).await, Err(refused), "{request:?}");
        }
        let rtsp = MediaAuthRequest {
            password: good.clone(),
            ..request("read", "vehicle-3", "rtsp", "127.0.0.1")
        };
        assert_eq!(
            hook.decide(&rtsp).await,
            Ok(()),
            "RTSP carries the ticket as its password"
        );
    }

    #[tokio::test]
    async fn readers_of_a_session_that_ends_are_kicked_and_its_ticket_dies() {
        let (hook, sessions, mediamtx) = hook(Publisher::NoCompanion).await;
        sessions.operator("good");
        let ticket = hook
            .tickets
            .issue(&operator_actor(), &cookie_header("good"))
            .unwrap();
        let read = |id: &str, protocol: &str| MediaAuthRequest {
            token: ticket.clone(),
            id: id.to_owned(),
            ..request("read", "vehicle-3", protocol, "127.0.0.1")
        };
        hook.decide(&read("", "webrtc")).await.unwrap();
        hook.decide(&read("aaaa-1", "webrtc")).await.unwrap();
        hook.decide(&read("bbbb-2", "rtsp")).await.unwrap();
        assert_eq!(hook.tickets.readers(&ticket), ["aaaa-1", "bbbb-2"]);

        sessions.end("good");
        let kicked = async {
            loop {
                if mediamtx.kicked.lock().unwrap().len() == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), kicked)
            .await
            .expect("both readers kicked");
        assert_eq!(
            *mediamtx.kicked.lock().unwrap(),
            ["webrtc/aaaa-1", "rtsp/bbbb-2"]
        );
        assert_eq!(
            hook.decide(&read("cccc-3", "webrtc")).await,
            Err(MediaAuthRefused::SessionInvalid)
        );
    }

    #[test]
    fn only_this_pc_calls_the_hook_and_never_through_a_proxy() {
        let headers = HeaderMap::new();
        assert!(caller_admitted(loopback(50000), &headers));
        assert!(caller_admitted("[::1]:50000".parse().unwrap(), &headers));
        assert!(caller_admitted(
            "[::ffff:127.0.0.1]:50000".parse().unwrap(),
            &headers
        ));
        assert!(!caller_admitted(
            "192.168.0.5:50000".parse().unwrap(),
            &headers
        ));
        for name in FORWARDING_HEADERS {
            let mut forwarded = HeaderMap::new();
            forwarded.insert(name, HeaderValue::from_static("192.168.0.5"));
            assert!(!caller_admitted(loopback(50000), &forwarded), "{name}");
        }
    }
}
