//! The HTTP frame every Simi domain plugs into.
//!
//! A domain declares each route with a [`RouteSpec`] (auth, audit, assistant
//! class) and hands its [`Routes`] to [`Api::nest`]. The assembly wraps every
//! route in one gate: Origin check on writes, auth, two-phase audit. Errors
//! leave as an [`ErrorEnvelope`] carrying a code, never a sentence.
//!
//! ```ignore
//! #[utoipa::path(post, path = "/links", request_body = NewLink, responses((status = 201, body = Link)))]
//! async fn add_link(actor: Actor, State(ops): State<Ops>, Json(body): Json<NewLink>)
//!     -> Result<Json<Link>, ApiError> { .. }
//!
//! pub fn routes(ops: Ops) -> Routes {
//!     Routes::new()
//!         .route(simi_http::routes!(add_link), RouteSpec {
//!             auth: Auth::Session(Role::Admin),
//!             audit: Audit::Audited(EventKind::setting("ops.link.add")),
//!             assistant: AssistantClass::Proposal,
//!         })
//!         .with_state(ops)
//! }
//! ```

mod audit;
mod auth;
mod error;
mod gate;
mod openapi;
mod origin;
mod route;
mod ws;

use std::sync::Arc;

use simi_store::Store;

pub use audit::MIGRATIONS;
pub use auth::{Actor, Authenticator, BoxFuture, Role, SESSION_COOKIE, Scope};
pub use error::{ApiError, DomainError, ErrorEnvelope, HttpError, Params};
pub use openapi::Api;
pub use origin::origin_allowed;
pub use route::{AssistantClass, Audit, Auth, EventKind, RouteInfo, RouteSpec, Routes};
/// Collects one `#[utoipa::path]` handler for [`Routes::route`]. The calling
/// crate needs `axum` and `utoipa` as dependencies.
pub use utoipa_axum::routes;
pub use ws::{CLOSE_FORBIDDEN, CLOSE_UNAUTHORIZED, SEND_DEADLINE, Socket, WsUpgrade};

/// What the gate needs at run time. Cheap to clone.
#[derive(Clone)]
pub struct ApiContext {
    store: Store,
    authenticator: Arc<dyn Authenticator>,
}

impl ApiContext {
    /// `store` must have [`MIGRATIONS`] applied.
    pub fn new(store: Store, authenticator: Arc<dyn Authenticator>) -> ApiContext {
        ApiContext {
            store,
            authenticator,
        }
    }
}
