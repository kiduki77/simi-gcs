//! `/api/ops/v1`: MAVLink links, stream rates, and the two admin decisions about links (retiring a
//! signing key, trusting a board). Operators read; only admins change anything, and every change
//! is audited.

use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ops_api::{
    Baud, Blocker, BoardId, Host, IdentityState, LinkAdmin, LinkAdminError, LinkControl,
    LinkEndpoint, LinkId, LinkOrigin, LinkPhase, LinkRole, LinkState, LinkStatus, SerialDevice,
    Stamp, Sysid,
};
use ops_link::{BookError, LinkBook, LinkManager, StreamRate, StreamRates};
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes, record_audit,
};
use utoipa::ToSchema;

use crate::assembly::ops::Ops;
use crate::config::PortRange;

const ADD: EventKind = EventKind::setting("ops.link.add");
const REMOVE: EventKind = EventKind::setting("ops.link.remove");
/// The second row of a removal that left an armed or unknown vehicle with no route, written with
/// the deletion. It names the vehicles the admin confirmed.
const REMOVE_SOLE_ROUTE: EventKind = EventKind::setting("ops.link.remove_sole_route");
const STREAM_RATES: EventKind = EventKind::setting("ops.link.stream_rates");
const RETIRE_KEY: EventKind = EventKind::setting("ops.link.retire_signing_key");
const TRUST_BOARD: EventKind = EventKind::setting("ops.identity.trust_board");

#[derive(Clone)]
struct LinksState {
    manager: LinkManager,
    book: Arc<LinkBook>,
    /// UDP ports a listening link may bind: the ones the installer opens in the firewall.
    udp_ports: PortRange,
}

pub fn routes(ops: &Ops) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let admin = |kind| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(kind),
        assistant: AssistantClass::Forbidden,
    };
    let audited_with_change = RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::NotAudited(
            "audited in the change's own transaction with what was set, so the row exists exactly \
             when the change committed",
        ),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(list_links), read)
        .route(simi_http::handler!(serial_ports), read)
        .route(simi_http::handler!(get_stream_rates), read)
        .route(simi_http::handler!(add_link), audited_with_change)
        .route(simi_http::handler!(remove_link), admin(REMOVE))
        .route(simi_http::handler!(put_stream_rates), audited_with_change)
        .route(simi_http::handler!(retire_signing_key), admin(RETIRE_KEY))
        .route(simi_http::handler!(trust_board), admin(TRUST_BOARD))
        .with_state(LinksState {
            manager: ops.manager.clone(),
            book: ops.book.clone(),
            udp_ports: ops.udp_ports,
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum LinkRoleName {
    Primary,
    Secondary,
    Recovery,
}

impl From<LinkRoleName> for LinkRole {
    fn from(role: LinkRoleName) -> Self {
        match role {
            LinkRoleName::Primary => LinkRole::Primary,
            LinkRoleName::Secondary => LinkRole::Secondary,
            LinkRoleName::Recovery => LinkRole::Recovery,
        }
    }
}

impl From<LinkRole> for LinkRoleName {
    fn from(role: LinkRole) -> Self {
        match role {
            LinkRole::Primary => LinkRoleName::Primary,
            LinkRole::Secondary => LinkRoleName::Secondary,
            LinkRole::Recovery => LinkRoleName::Recovery,
        }
    }
}

/// Where a link connects. A serial port is a telemetry radio; the others are IP links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum LinkEndpointBody {
    Serial {
        device: String,
        baud: u32,
    },
    /// Listens on `address:port`. `port` must be one of the GCS MAVLink ports.
    UdpListen {
        #[schema(value_type = String)]
        address: IpAddr,
        port: u16,
    },
    UdpClient {
        host: String,
        port: u16,
    },
    TcpClient {
        host: String,
        port: u16,
    },
}

impl LinkEndpointBody {
    pub(crate) fn parse(&self, udp_ports: PortRange) -> Result<LinkEndpoint, LinksError> {
        let invalid = |field| LinksError::InvalidEndpoint { field };
        let port = |port: u16| NonZeroU16::new(port).ok_or(invalid("port"));
        Ok(match self {
            LinkEndpointBody::Serial { device, baud } => LinkEndpoint::Serial {
                device: SerialDevice::new(device).ok_or(invalid("device"))?,
                baud: Baud::new(*baud).ok_or(invalid("baud"))?,
            },
            LinkEndpointBody::UdpListen { address, port } => {
                if !udp_ports.contains(*port) {
                    return Err(invalid("port"));
                }
                LinkEndpoint::UdpListen {
                    bind: SocketAddr::new(*address, *port),
                }
            }
            LinkEndpointBody::UdpClient { host, port: number } => LinkEndpoint::UdpClient {
                host: Host::new(host).ok_or(invalid("host"))?,
                port: port(*number)?,
            },
            LinkEndpointBody::TcpClient { host, port: number } => LinkEndpoint::TcpClient {
                host: Host::new(host).ok_or(invalid("host"))?,
                port: port(*number)?,
            },
        })
    }

    fn of(endpoint: &LinkEndpoint) -> Self {
        match endpoint {
            LinkEndpoint::Serial { device, baud } => LinkEndpointBody::Serial {
                device: device.as_str().to_owned(),
                baud: baud.get(),
            },
            LinkEndpoint::UdpListen { bind } => LinkEndpointBody::UdpListen {
                address: bind.ip(),
                port: bind.port(),
            },
            LinkEndpoint::UdpClient { host, port } => LinkEndpointBody::UdpClient {
                host: host.as_str().to_owned(),
                port: port.get(),
            },
            LinkEndpoint::TcpClient { host, port } => LinkEndpointBody::TcpClient {
                host: host.as_str().to_owned(),
                port: port.get(),
            },
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewLink {
    endpoint: LinkEndpointBody,
    /// Primary when left out.
    role: Option<LinkRoleName>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum LinkOriginName {
    Fixed,
    Manual,
    Discovered,
    Registry,
    Sim,
}

impl From<LinkOrigin> for LinkOriginName {
    fn from(origin: LinkOrigin) -> Self {
        match origin {
            LinkOrigin::Fixed => LinkOriginName::Fixed,
            LinkOrigin::Manual => LinkOriginName::Manual,
            LinkOrigin::Discovered => LinkOriginName::Discovered,
            LinkOrigin::Registry => LinkOriginName::Registry,
            LinkOrigin::Sim { .. } => LinkOriginName::Sim,
        }
    }
}

/// `age_ms` counts from when the phase began (opening, dead) or from the last HEARTBEAT (alive).
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
enum LinkPhaseView {
    Opening { age_ms: u64 },
    Alive { age_ms: u64 },
    Dead { age_ms: u64 },
}

/// The signed vehicles a link hears. Keys belong to vehicles, not to links.
#[derive(Debug, Serialize, ToSchema)]
struct LinkSigningView {
    /// Their frames pass the signature check on this link.
    verified: Vec<u8>,
    /// Their frames arrive unsigned, badly signed or replayed, and the vehicle does not enforce
    /// signing.
    unverified: Vec<u8>,
}

/// The last RADIO_STATUS of a telemetry radio on the link, in the radio's units. `null` where
/// the radio said unknown.
#[derive(Debug, Serialize, ToSchema)]
struct LinkRadioView {
    rssi: Option<u8>,
    remote_rssi: Option<u8>,
    noise: Option<u8>,
    remote_noise: Option<u8>,
    age_ms: u64,
}

#[derive(Debug, Serialize, ToSchema)]
struct LinkView {
    /// Valid until the GCS restarts; a saved link comes back with a new id.
    id: u32,
    endpoint: LinkEndpointBody,
    role: LinkRoleName,
    origin: LinkOriginName,
    phase: LinkPhaseView,
    /// Vehicles whose autopilot this link hears.
    vehicles: Vec<u8>,
    /// Vehicles in `vehicles` that get only emergency commands (RTL, LAND, mode and speed
    /// changes) on this link, because of their identity state (spec A-15).
    restricted: Vec<u8>,
    /// `null` while the link hears no signed vehicle.
    signing: Option<LinkSigningView>,
    /// `null` until a radio on the link reports.
    radio: Option<LinkRadioView>,
}

/// How a vehicle is reached. `link` is the route its commands take.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
enum VehicleRouteView {
    NeverSeen,
    Alive {
        link: u32,
        priority: u8,
        signed: bool,
    },
    Lost {
        last_link: u32,
        age_ms: u64,
    },
}

/// Spec A-15. A board is `uid:<16 hex>` or `uid2:<36 hex>`.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
enum VehicleIdentityView {
    Ok,
    /// Two boards answer as this sysid. Only emergency commands go out.
    Conflict {
        links: Vec<u32>,
    },
    /// `kept` is trusted. Normal commands go only on `routable`; when it is empty they are
    /// refused and only emergency commands go out.
    Restricted {
        kept: String,
        routable: Vec<u32>,
    },
}

#[derive(Debug, Serialize, ToSchema)]
struct LinkedVehicleView {
    sysid: u8,
    route: VehicleRouteView,
    identity: VehicleIdentityView,
    /// The flight controller boards heard as this sysid. An admin trusts one of these.
    boards: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
struct LinksView {
    links: Vec<LinkView>,
    vehicles: Vec<LinkedVehicleView>,
}

fn age_ms(at: Stamp, now: Instant) -> u64 {
    let age = now.saturating_duration_since(at.mono).as_millis();
    u64::try_from(age).unwrap_or(u64::MAX)
}

fn sysids(sysids: &[Sysid]) -> Vec<u8> {
    sysids.iter().map(|sysid| sysid.get()).collect()
}

fn link_ids(links: &[LinkId]) -> Vec<u32> {
    links.iter().map(|link| link.get()).collect()
}

fn link_view(status: LinkStatus, now: Instant) -> LinkView {
    LinkView {
        id: status.id.get(),
        endpoint: LinkEndpointBody::of(&status.endpoint),
        role: status.role.into(),
        origin: status.origin.into(),
        phase: match status.phase {
            LinkPhase::Opening { since } => LinkPhaseView::Opening {
                age_ms: age_ms(since, now),
            },
            LinkPhase::Alive { last_heartbeat } => LinkPhaseView::Alive {
                age_ms: age_ms(last_heartbeat, now),
            },
            LinkPhase::Dead { since } => LinkPhaseView::Dead {
                age_ms: age_ms(since, now),
            },
        },
        vehicles: sysids(&status.vehicles),
        restricted: sysids(&status.restricted),
        signing: status.signing.map(|signing| LinkSigningView {
            verified: sysids(&signing.verified),
            unverified: sysids(&signing.unverified),
        }),
        radio: status.radio.map(|radio| LinkRadioView {
            rssi: radio.rssi,
            remote_rssi: radio.remote_rssi,
            noise: radio.noise,
            remote_noise: radio.remote_noise,
            age_ms: age_ms(radio.at, now),
        }),
    }
}

fn board_text(board: BoardId) -> String {
    match board {
        BoardId::Uid(uid) => format!("uid:{uid:016x}"),
        BoardId::Uid2(uid2) => format!("uid2:{}", hex::encode(uid2)),
    }
}

/// Reads only the text [`board_text`] writes: lowercase hex of the exact width.
fn board_of(text: &str) -> Option<BoardId> {
    let canonical = |digits: &str, width: usize| {
        digits.len() == width
            && digits
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if let Some(uid) = text.strip_prefix("uid:") {
        return canonical(uid, 16)
            .then(|| u64::from_str_radix(uid, 16).ok())
            .flatten()
            .map(BoardId::Uid);
    }
    let uid2 = text.strip_prefix("uid2:")?;
    if !canonical(uid2, 36) {
        return None;
    }
    Some(BoardId::Uid2(hex::decode(uid2).ok()?.try_into().ok()?))
}

/// Every link and every vehicle a link hears, with why a vehicle may refuse normal commands.
#[utoipa::path(get, path = "/links", responses((status = 200, body = LinksView)))]
async fn list_links(State(state): State<LinksState>) -> Json<LinksView> {
    let now = Instant::now();
    let links = state
        .manager
        .link_statuses()
        .into_iter()
        .map(|status| link_view(status, now))
        .collect();
    let vehicles = state
        .manager
        .vehicle_links()
        .borrow()
        .iter()
        .map(|(sysid, vehicle)| LinkedVehicleView {
            sysid: sysid.get(),
            route: match vehicle.link {
                LinkState::NeverSeen => VehicleRouteView::NeverSeen,
                LinkState::Alive { route, .. } => VehicleRouteView::Alive {
                    link: route.link.get(),
                    priority: route.priority.0,
                    signed: route.signed,
                },
                LinkState::Lost { since, last_route } => VehicleRouteView::Lost {
                    last_link: last_route.link.get(),
                    age_ms: age_ms(since, now),
                },
            },
            identity: match &vehicle.identity {
                IdentityState::Ok => VehicleIdentityView::Ok,
                IdentityState::Conflict { links } => VehicleIdentityView::Conflict {
                    links: link_ids(links),
                },
                IdentityState::Restricted { kept, routable } => VehicleIdentityView::Restricted {
                    kept: board_text(*kept),
                    routable: link_ids(routable),
                },
            },
            boards: vehicle.boards.iter().copied().map(board_text).collect(),
        })
        .collect();
    Json(LinksView { links, vehicles })
}

/// Adds a link and saves it, so it comes back after a restart.
#[utoipa::path(post, path = "/links", request_body = NewLink, responses((status = 201, body = LinkView)))]
async fn add_link(
    actor: Actor,
    State(state): State<LinksState>,
    Json(body): Json<NewLink>,
) -> Result<(StatusCode, Json<LinkView>), ApiError> {
    let endpoint = body.endpoint.parse(state.udp_ports)?;
    let role_name = body.role.unwrap_or(LinkRoleName::Primary);
    let created_by = actor_name(&actor);
    let audited = json!({
        "endpoint": LinkEndpointBody::of(&endpoint),
        "role": role_name,
    });
    let link = state
        .book
        .add(endpoint, role_name.into(), &created_by, move |tx, link| {
            let target = format!("{}/links/{}", crate::assembly::OPS_API, link.get());
            let mut params = audited;
            params["link"] = link.get().into();
            record_audit(tx, &actor, ADD, &target, &params)
        })
        .await
        .map_err(LinksError::from)?;
    let status = state
        .manager
        .link_statuses()
        .into_iter()
        .find(|status| status.id == link)
        .ok_or(LinksError::UnknownLink)?;
    Ok((StatusCode::CREATED, Json(link_view(status, Instant::now()))))
}

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct RemoveQuery {
    /// The `vehicle_name` a `confirm_required` answer named, to remove the only route of a
    /// vehicle that is armed or whose armed state is unknown.
    confirm: Option<String>,
}

/// Removes an operator's link. When that leaves a vehicle that may be armed with no route, the
/// first call answers 409 `confirm_required` with `vehicle_name`, and a second call with
/// `?confirm=<vehicle_name>` removes it.
#[utoipa::path(delete, path = "/links/{id}", params(("id" = u32, Path), RemoveQuery), responses((status = 204)))]
async fn remove_link(
    actor: Actor,
    State(state): State<LinksState>,
    Path(id): Path<u32>,
    Query(query): Query<RemoveQuery>,
) -> Result<StatusCode, ApiError> {
    let link = LinkId::new(id);
    let target = format!("{}/links/{id}", crate::assembly::OPS_API);
    state
        .book
        .remove(link, query.confirm.as_deref(), move |tx, vehicle_name| {
            let params = json!({
                "link": id,
                "vehicle_name": vehicle_name,
                "guard_site": "link_remove_sole_route",
            });
            record_audit(tx, &actor, REMOVE_SOLE_ROUTE, &target, &params)
        })
        .await
        .map_err(LinksError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize, ToSchema)]
struct SerialPortView {
    device: String,
    description: Option<String>,
    manufacturer: Option<String>,
    vid: Option<u16>,
    pid: Option<u16>,
}

/// The serial ports this PC has, for a radio link.
#[utoipa::path(get, path = "/links/serial-ports", responses((status = 200, body = Vec<SerialPortView>)))]
async fn serial_ports() -> Result<Json<Vec<SerialPortView>>, ApiError> {
    let ports = tokio::task::spawn_blocking(ops_link::serial_ports)
        .await
        .map_err(|_| LinksError::SerialPortsUnavailable)?
        .map_err(|error| {
            tracing::warn!(%error, "serial ports not listed");
            LinksError::SerialPortsUnavailable
        })?;
    Ok(Json(
        ports
            .into_iter()
            .map(|port| SerialPortView {
                device: port.device,
                description: port.description,
                manufacturer: port.manufacturer,
                vid: port.vid,
                pid: port.pid,
            })
            .collect(),
    ))
}

/// Telemetry rates asked of each vehicle, 1 to 50 Hz, by link kind. PX4 keeps its own rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct StreamRatesBody {
    /// Serial links. 4 Hz unless set.
    radio_hz: u8,
    /// UDP and TCP links. 10 Hz unless set.
    ip_hz: u8,
}

impl From<StreamRates> for StreamRatesBody {
    fn from(rates: StreamRates) -> Self {
        StreamRatesBody {
            radio_hz: rates.radio.hz(),
            ip_hz: rates.ip.hz(),
        }
    }
}

#[utoipa::path(get, path = "/stream-rates", responses((status = 200, body = StreamRatesBody)))]
async fn get_stream_rates(
    State(state): State<LinksState>,
) -> Result<Json<StreamRatesBody>, ApiError> {
    let rates = state.book.stream_rates().await.map_err(LinksError::from)?;
    Ok(Json(rates.into()))
}

/// Saves the rates and asks every vehicle again at once.
#[utoipa::path(put, path = "/stream-rates", request_body = StreamRatesBody, responses((status = 200, body = StreamRatesBody)))]
async fn put_stream_rates(
    actor: Actor,
    State(state): State<LinksState>,
    Json(body): Json<StreamRatesBody>,
) -> Result<Json<StreamRatesBody>, ApiError> {
    let rates = StreamRates {
        radio: StreamRate::new(body.radio_hz).ok_or(LinksError::InvalidStreamRate)?,
        ip: StreamRate::new(body.ip_hz).ok_or(LinksError::InvalidStreamRate)?,
    };
    let target = format!("{}/stream-rates", crate::assembly::OPS_API);
    let params = json!(StreamRatesBody::from(rates));
    state
        .book
        .set_stream_rates(rates, move |tx| {
            record_audit(tx, &actor, STREAM_RATES, &target, &params)
        })
        .await
        .map_err(LinksError::from)?;
    Ok(Json(rates.into()))
}

/// Every link stops accepting and using the vehicle's retired signing key if its version is
/// `version` or older. Nothing happens when the vehicle has no such key.
#[utoipa::path(post, path = "/links/signing/{sysid}/retire/{version}", params(("sysid" = u8, Path), ("version" = u32, Path)), responses((status = 204)))]
async fn retire_signing_key(
    State(state): State<LinksState>,
    Path((sysid, version)): Path<(u8, u32)>,
) -> Result<StatusCode, ApiError> {
    let sysid = Sysid::new(sysid).ok_or(LinksError::InvalidSysid)?;
    state
        .manager
        .retire_signing_key(sysid, version)
        .await
        .map_err(LinksError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Ends an identity conflict (spec A-15) by trusting `board` as `sysid`. The board must be one a
/// link hearing the sysid reported, as `boards` lists it.
#[utoipa::path(post, path = "/vehicles/{sysid}/identity/trust/{board}", params(("sysid" = u8, Path), ("board" = String, Path)), responses((status = 204)))]
async fn trust_board(
    State(state): State<LinksState>,
    Path((sysid, board)): Path<(u8, String)>,
) -> Result<StatusCode, ApiError> {
    let sysid = Sysid::new(sysid).ok_or(LinksError::InvalidSysid)?;
    let board = board_of(&board).ok_or(LinksError::InvalidBoard)?;
    state
        .manager
        .acknowledge_identity(sysid, board)
        .await
        .map_err(LinksError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

#[derive(Debug)]
pub(crate) enum LinksError {
    /// `field` is the part of the endpoint that is not valid.
    InvalidEndpoint {
        field: &'static str,
    },
    DuplicateLink {
        existing: LinkId,
    },
    UnknownLink,
    /// Only links an operator added are removed here.
    UnmanagedLink {
        origin: LinkOrigin,
    },
    /// Removing the link leaves `vehicle_name` with no route while it may be armed.
    ConfirmRequired {
        vehicle_name: String,
    },
    /// Removing a fixed link strands these vehicles while they may be armed. Nothing changed.
    Blocked(Vec<Blocker>),
    InvalidStreamRate,
    InvalidSysid,
    InvalidBoard,
    /// No link that hears the sysid reported this board.
    UnknownBoard,
    /// The link's stored signing timestamps could not be read, so it was not opened.
    SigningTimestampsUnreadable,
    LinkManagerStopped,
    StoreUnavailable,
    SerialPortsUnavailable,
}

impl From<LinkAdminError> for LinksError {
    fn from(error: LinkAdminError) -> Self {
        match error {
            LinkAdminError::UnknownLink(_) => LinksError::UnknownLink,
            LinkAdminError::EndpointInUse { existing } => LinksError::DuplicateLink { existing },
            LinkAdminError::ManagerStopped => LinksError::LinkManagerStopped,
            LinkAdminError::UnknownBoard => LinksError::UnknownBoard,
            LinkAdminError::SigningTimestampsUnreadable => LinksError::SigningTimestampsUnreadable,
        }
    }
}

impl From<BookError> for LinksError {
    fn from(error: BookError) -> Self {
        match error {
            BookError::Admin(error) => error.into(),
            BookError::Unmanaged(origin) => LinksError::UnmanagedLink { origin },
            BookError::ConfirmRequired { vehicle_name } => {
                LinksError::ConfirmRequired { vehicle_name }
            }
            BookError::Blocked(blockers) => LinksError::Blocked(blockers),
            BookError::Store(error) => {
                tracing::error!(%error, "link store failed");
                LinksError::StoreUnavailable
            }
        }
    }
}

impl DomainError for LinksError {
    fn code(&self) -> &'static str {
        match self {
            LinksError::InvalidEndpoint { .. } => "invalid_link_endpoint",
            LinksError::DuplicateLink { .. } => "duplicate_link",
            LinksError::UnknownLink => "unknown_link",
            LinksError::UnmanagedLink { .. } => "unmanaged_link",
            LinksError::ConfirmRequired { .. } => "confirm_required",
            LinksError::Blocked(_) => "maintenance_blocked",
            LinksError::InvalidStreamRate => "invalid_stream_rate",
            LinksError::InvalidSysid => "invalid_sysid",
            LinksError::InvalidBoard => "invalid_board",
            LinksError::UnknownBoard => "unknown_board",
            LinksError::SigningTimestampsUnreadable => "signing_timestamps_unreadable",
            LinksError::LinkManagerStopped => "link_manager_stopped",
            LinksError::StoreUnavailable => "store_unavailable",
            LinksError::SerialPortsUnavailable => "serial_ports_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            LinksError::InvalidEndpoint { .. }
            | LinksError::InvalidStreamRate
            | LinksError::InvalidSysid
            | LinksError::InvalidBoard => StatusCode::UNPROCESSABLE_ENTITY,
            LinksError::DuplicateLink { .. }
            | LinksError::ConfirmRequired { .. }
            | LinksError::Blocked(_)
            | LinksError::UnknownBoard => StatusCode::CONFLICT,
            LinksError::UnknownLink => StatusCode::NOT_FOUND,
            LinksError::UnmanagedLink { .. } => StatusCode::FORBIDDEN,
            LinksError::LinkManagerStopped
            | LinksError::StoreUnavailable
            | LinksError::SigningTimestampsUnreadable
            | LinksError::SerialPortsUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            LinksError::InvalidEndpoint { field } => {
                params.insert("field".into(), (*field).into());
            }
            LinksError::DuplicateLink { existing } => {
                params.insert("existing".into(), existing.get().into());
            }
            LinksError::UnmanagedLink { origin } => {
                params.insert("origin".into(), json!(LinkOriginName::from(*origin)));
            }
            LinksError::ConfirmRequired { vehicle_name } => {
                params.insert("vehicle_name".into(), vehicle_name.clone().into());
            }
            LinksError::Blocked(blockers) => {
                params.insert(
                    "blockers".into(),
                    crate::assembly::platform::first_run::blockers_param(blockers),
                );
            }
            _ => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "links_add_link_invalid_link_endpoint",
            "links_invalid_link_endpoint",
            "links_duplicate_link",
            "links_unknown_link",
            "links_unmanaged_link",
            // The old link service had not started; here the manager has stopped.
            "links_not_started",
            // The old config file could not be read back; here the database failed.
            "links_put_stream_rates_invalid_config",
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boards_read_back_from_their_text() {
        for board in [
            BoardId::Uid(0xAB),
            BoardId::Uid(u64::MAX),
            BoardId::Uid2([7; 18]),
        ] {
            assert_eq!(board_of(&board_text(board)), Some(board));
        }
        assert_eq!(board_text(BoardId::Uid(0xAB)), "uid:00000000000000ab");
        for bad in [
            "",
            "uid:ab",
            "uid:zzzzzzzzzzzzzzzz",
            "uid:+00000000000000a",
            "uid:00000000000000AB",
            "uid2:0102",
            "uid2:ABABABABABABABABABABABABABABABABABAB",
            "serial:1",
        ] {
            assert_eq!(board_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn link_errors_cover_ops_rows_of_the_error_table() {
        let table = include_str!("../../../../parity/error_semantics/table.tsv");
        let ops_rows: Vec<&str> = table
            .lines()
            .skip(1)
            .filter_map(|line| {
                let columns: Vec<&str> = line.split('\t').collect();
                (columns[3] == "ops").then_some(columns[0])
            })
            .collect();
        for situation in LinksError::situations() {
            assert!(
                ops_rows.contains(situation),
                "{situation} is not an ops row"
            );
        }
    }

    #[test]
    fn a_listening_link_binds_only_a_gcs_mavlink_port() {
        let ports = crate::config::GcsConfig::default().mavlink_ports;
        let listen = |port| LinkEndpointBody::UdpListen {
            address: IpAddr::from([0, 0, 0, 0]),
            port,
        };
        assert!(listen(14600).parse(ports).is_ok());
        for port in [14550, 14850] {
            assert!(matches!(
                listen(port).parse(ports),
                Err(LinksError::InvalidEndpoint { field: "port" })
            ));
        }
    }
}
