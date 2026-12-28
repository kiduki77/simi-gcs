//! Pairing with Simi Studio and the TLS listener Studio calls.
//!
//! The listener (8443) serves `/api/studio-link/v1` here and the `sim`
//! operations of [`super::sim_host`]. It is not the browser's port: every
//! connection presents a client certificate, and a service token works
//! only from the certificate it was pinned to at pairing. Tokens therefore
//! reach nothing on the HTTP listener, where no route accepts them.
//!
//! 1. An admin opens a 10-character code (`POST /api/platform/v1/studio-link/code`).
//! 2. The Studio finds the GCS by mDNS `_simi-gcs._tcp` (TXT `fp`, the
//!    certificate fingerprint) or by a typed address, connects with its own
//!    certificate, and sends a proof of the code (see [`pair`]).
//! 3. The GCS pins the Studio's fingerprint into a new service token and
//!    answers with the token and its own proof. The Studio pins the GCS
//!    fingerprint it saw in the handshake.

mod check;
mod pair;
#[cfg(test)]
pub(crate) mod tests;
mod tls;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use accounts::service_token::{NewServiceToken, TokenScope};
use accounts::{Accounts, AuthError};
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::serve::Listener as _;
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, Api, ApiContext, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind,
    HttpError, Role, RouteSpec, Routes, Scope,
};
use simi_identity::GcsIdentity;
use tokio::sync::Mutex;
use utoipa::ToSchema;

use super::platform::listener::Connections;
use check::{CheckReport, SlotPorts};
pub use tls::{Fingerprint, PinnedStudio, StudioListener, StudioPeer, StudioTransport};

use pair::{CodeSlot, ProofKey, Side};

pub const STUDIO_LINK_API: &str = "/api/studio-link/v1";
pub const MDNS_SERVICE: &str = "_simi-gcs._tcp.local.";

/// A check request padded for the throughput baseline stays under this.
const MAX_CHECK_BODY: usize = 8 * 1024 * 1024;

/// Cheap to clone.
#[derive(Clone)]
pub struct StudioLink {
    inner: Arc<Inner>,
}

struct Inner {
    accounts: Accounts,
    gcs_id: String,
    fingerprint: Fingerprint,
    tls: rustls::ServerConfig,
    codes: Mutex<CodeSlot>,
}

impl StudioLink {
    pub fn new(identity: &GcsIdentity, accounts: Accounts) -> StudioLink {
        StudioLink {
            inner: Arc::new(Inner {
                accounts,
                gcs_id: identity.gcs_id().to_owned(),
                fingerprint: Fingerprint::of(&identity.tls_certificate()),
                tls: tls::server_config(identity),
                codes: Mutex::new(CodeSlot::default()),
            }),
        }
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.inner.fingerprint
    }

    /// The admin's route, nested under `/api/platform/v1` on the HTTP
    /// listener.
    pub fn admin_routes(&self) -> Routes {
        Routes::new()
            .route(
                simi_http::handler!(open_code),
                RouteSpec {
                    auth: Auth::Session(Role::Admin),
                    audit: Audit::Audited(EventKind::setting("platform.studio_link.code")),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .with_state(self.clone())
    }

    /// The router the studio-link listener serves, behind the same gate
    /// and audit table as the HTTP listener. `sim` is nested at
    /// [`sim_api::SIM_API`].
    pub fn router(&self, ctx: ApiContext, sim: Routes) -> Router {
        let (router, _) = Api::new(ctx)
            .nest(STUDIO_LINK_API, self.link_routes())
            .nest(sim_api::SIM_API, sim)
            .into_parts();
        router.layer(from_fn_with_state(self.clone(), require_pinned_peer))
    }

    fn link_routes(&self) -> Routes {
        Routes::new()
            .route(
                simi_http::handler!(pair_studio),
                RouteSpec {
                    auth: Auth::Public,
                    audit: Audit::NotAudited(
                        "the code is the credential; a success is audited in the \
                         transaction that issues the token",
                    ),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .route(
                simi_http::handler!(check_slot),
                RouteSpec {
                    auth: Auth::ServiceToken(Scope::SimAttach),
                    audit: Audit::NotAudited("probes the network, changes nothing"),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .route(
                simi_http::handler!(time),
                RouteSpec {
                    auth: Auth::ServiceToken(Scope::SimAttach),
                    audit: Audit::NotAudited("read only"),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .with_state(self.clone())
    }

    /// Binds the studio-link listener.
    pub async fn bind(&self, addr: SocketAddr) -> std::io::Result<StudioListener> {
        let tcp = tokio::net::TcpListener::bind(addr).await?;
        StudioListener::new(tcp, self.inner.tls.clone())
    }

    /// Advertises `_simi-gcs._tcp` on every interface. `None` when mDNS
    /// cannot start; the Studio can still type the address. Dropping the
    /// daemon does not stop it; call `shutdown`.
    pub fn advertise(&self, port: u16) -> Option<mdns_sd::ServiceDaemon> {
        let gcs_id = &self.inner.gcs_id;
        let advertised = mdns_sd::ServiceDaemon::new().and_then(|daemon| {
            let info = mdns_sd::ServiceInfo::new(
                MDNS_SERVICE,
                gcs_id,
                &format!("{gcs_id}.local."),
                "",
                port,
                &[("fp", self.inner.fingerprint.hex()), ("id", gcs_id.clone())][..],
            )?
            .enable_addr_auto();
            daemon.register(info)?;
            Ok(daemon)
        });
        match advertised {
            Ok(daemon) => Some(daemon),
            Err(error) => {
                tracing::warn!(%error, "mDNS advertising failed; Studio must type the address");
                None
            }
        }
    }
}

/// Serves the studio-link router over HTTP/1.1 until `shutdown` resolves, then drains the
/// connections as the main listener does.
pub async fn serve(
    router: Router,
    mut listener: StudioListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let connections = Connections::new();
    tokio::pin!(shutdown);
    loop {
        let (io, peer) = tokio::select! {
            accepted = listener.accept() => accepted,
            () = &mut shutdown => break,
        };
        connections.spawn(io, peer, router.clone());
    }
    connections.drain().await;
    Ok(())
}

/// Refusals the studio-link routes make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StudioLinkError {
    /// No code is open, it expired, it was burned, or the proof is wrong.
    PairingCodeInvalid,
    /// The bearer token was pinned to another Studio certificate.
    PeerMismatch,
    /// Slots are 0 to 15.
    InvalidSlot,
}

impl DomainError for StudioLinkError {
    fn code(&self) -> &'static str {
        match self {
            StudioLinkError::PairingCodeInvalid => "pairing_code_invalid",
            StudioLinkError::PeerMismatch => "peer_mismatch",
            StudioLinkError::InvalidSlot => "invalid_slot",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            StudioLinkError::PairingCodeInvalid | StudioLinkError::PeerMismatch => {
                StatusCode::FORBIDDEN
            }
            StudioLinkError::InvalidSlot => StatusCode::UNPROCESSABLE_ENTITY,
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl IntoResponse for StudioLinkError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

/// A token sent from a certificate other than the one it was pinned to is
/// refused before the gate sees it.
async fn require_pinned_peer(
    State(link): State<StudioLink>,
    ConnectInfo(peer): ConnectInfo<StudioPeer>,
    request: Request,
    next: Next,
) -> Response {
    match link.inner.accounts.bearer_peer(request.headers()).await {
        Ok(Some(pinned)) if pinned != peer.fingerprint.hex() => {
            tracing::warn!(addr = %peer.addr, "service token sent from another certificate");
            StudioLinkError::PeerMismatch.into_response()
        }
        Ok(_) => next.run(request).await,
        Err(error) => error.into_response(),
    }
}

/// A freshly opened pairing code. It is shown to the admin and never
/// stored or logged. `Debug` does not print the code.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct PairingCodeView {
    /// `XXXXX-XXXXX`, Crockford base32.
    pub code: String,
    pub expires_in_s: u64,
    /// Hex SHA-256 of the GCS certificate, for the engineer to compare with
    /// what the Studio shows.
    pub gcs_fingerprint: String,
}

impl std::fmt::Debug for PairingCodeView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingCodeView")
            .field("code", &"..")
            .field("expires_in_s", &self.expires_in_s)
            .field("gcs_fingerprint", &self.gcs_fingerprint)
            .finish()
    }
}

/// Opens a 10-character pairing code for 10 minutes, replacing any open one.
#[utoipa::path(post, path = "/studio-link/code", responses((status = 201, body = PairingCodeView)))]
async fn open_code(
    State(link): State<StudioLink>,
    actor: Actor,
) -> (StatusCode, Json<PairingCodeView>) {
    let mut codes = link.inner.codes.lock().await;
    let code = codes.open(actor, Instant::now());
    let view = PairingCodeView {
        code: pair::display_code(&code),
        expires_in_s: pair::CODE_LIFETIME.as_secs(),
        gcs_fingerprint: link.inner.fingerprint.hex(),
    };
    (StatusCode::CREATED, Json(view))
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PairRequest {
    /// What the security screen lists and audit rows name.
    pub studio_name: String,
    /// Hex `HMAC-SHA256` of the code-derived key over the two fingerprints
    /// (see the pairing module).
    pub proof: String,
    /// The port of the Studio's own TLS listener, where the GCS asks for rehearsals. The GCS
    /// reaches it at this connection's IP. Without it the GCS asks this Studio for none.
    #[serde(default)]
    pub studio_port: Option<u16>,
}

/// `Debug` does not print the token.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct PairResponse {
    pub gcs_id: String,
    pub gcs_fingerprint: String,
    /// The fingerprint the GCS pinned, as it saw the Studio's certificate.
    pub studio_fingerprint: String,
    pub token_id: i64,
    /// `Authorization: Bearer` value. Shown once.
    pub token: String,
    /// The GCS's proof that it saw the same code.
    pub proof: String,
}

impl std::fmt::Debug for PairResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairResponse")
            .field("gcs_id", &self.gcs_id)
            .field("gcs_fingerprint", &self.gcs_fingerprint)
            .field("studio_fingerprint", &self.studio_fingerprint)
            .field("token_id", &self.token_id)
            .field("token", &"..")
            .field("proof", &self.proof)
            .finish()
    }
}

/// Pairs the Studio on this connection when its proof matches the open
/// code, and issues it a `sim_attach` token pinned to its certificate.
#[utoipa::path(post, path = "/pair", request_body = PairRequest, responses((status = 201, body = PairResponse)))]
async fn pair_studio(
    State(link): State<StudioLink>,
    ConnectInfo(peer): ConnectInfo<StudioPeer>,
    Json(request): Json<PairRequest>,
) -> Result<(StatusCode, Json<PairResponse>), ApiError> {
    let proof = hex::decode(request.proof.trim())
        .ok()
        .filter(|proof| proof.len() == 32)
        .ok_or(StudioLinkError::PairingCodeInvalid)?;
    let gcs = link.inner.fingerprint;
    let studio = peer.fingerprint;
    // Held across the hash, so guesses run one at a time.
    let mut codes = link.inner.codes.lock().await;
    let attempt = codes
        .attempt(Instant::now())
        .ok_or(StudioLinkError::PairingCodeInvalid)?;
    let code = attempt.code;
    let key = tokio::task::spawn_blocking(move || ProofKey::derive(&code, gcs, studio))
        .await
        .expect("scrypt does not panic");
    if !key.verify(Side::Studio, gcs, studio, &proof) {
        tracing::info!(addr = %peer.addr, "pairing proof refused");
        return Err(StudioLinkError::PairingCodeInvalid.into());
    }
    let issued = link
        .inner
        .accounts
        .issue_service_token(
            &attempt.issuer,
            NewServiceToken {
                name: request.studio_name,
                scope: TokenScope::SimAttach,
                peer_fingerprint: studio.hex(),
                studio_addr: request
                    .studio_port
                    .map(|port| SocketAddr::new(peer.addr.ip().to_canonical(), port)),
            },
        )
        .await;
    // A code whose admin lost the role can never issue; spend it.
    if matches!(issued, Ok(_) | Err(AuthError::IssuerNotAdmin)) {
        codes.consume();
    }
    let issued = issued?;
    tracing::info!(addr = %peer.addr, token = issued.token.id, "Studio paired");
    Ok((
        StatusCode::CREATED,
        Json(PairResponse {
            gcs_id: link.inner.gcs_id.clone(),
            gcs_fingerprint: gcs.hex(),
            studio_fingerprint: studio.hex(),
            token_id: issued.token.id,
            token: issued.secret.expose().to_owned(),
            proof: hex::encode(key.proof(Side::Gcs, gcs, studio)),
        }),
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CheckRequest {
    /// 0 to 15.
    pub slot: u8,
    /// Ignored filler. A body of 64 KiB or more gets an upload throughput.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad: Option<String>,
}

/// Checks slot `slot` between this GCS and the calling sim PC. Takes two
/// to three seconds: the GCS listens for HEARTBEATs and dials the sim PC.
#[utoipa::path(post, path = "/check", request_body = CheckRequest, responses((status = 200, body = CheckReport)))]
async fn check_slot(
    ConnectInfo(peer): ConnectInfo<StudioPeer>,
    body: Body,
) -> Result<Json<CheckReport>, ApiError> {
    let started = Instant::now();
    let bytes = axum::body::to_bytes(body, MAX_CHECK_BODY)
        .await
        .map_err(|_| HttpError::Status(StatusCode::PAYLOAD_TOO_LARGE))?;
    let elapsed = started.elapsed();
    let request: CheckRequest = serde_json::from_slice(&bytes)
        .map_err(|_| HttpError::Status(StatusCode::UNPROCESSABLE_ENTITY))?;
    let ports = SlotPorts::of(request.slot).ok_or(StudioLinkError::InvalidSlot)?;
    let throughput_bps = (bytes.len() >= check::MIN_THROUGHPUT_BYTES && !elapsed.is_zero())
        .then(|| (bytes.len() as f64 * 8.0 / elapsed.as_secs_f64()) as u64);
    Ok(Json(
        check::run(request.slot, ports, peer.addr.ip(), throughput_bps).await,
    ))
}

/// The GCS's two timestamps of an NTP-style exchange. The Studio keeps its
/// own send and receive times and works out offset and round trip.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
pub struct TimeReply {
    pub received_unix_us: i64,
    pub sent_unix_us: i64,
}

#[utoipa::path(get, path = "/time", responses((status = 200, body = TimeReply)))]
async fn time() -> Json<TimeReply> {
    let received_unix_us = unix_us();
    Json(TimeReply {
        received_unix_us,
        sent_unix_us: unix_us(),
    })
}

fn unix_us() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_micros()).unwrap_or(i64::MAX)
}
