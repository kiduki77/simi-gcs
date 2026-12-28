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
//!         .route(simi_http::handler!(add_link), RouteSpec {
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
mod instant;
mod openapi;
mod origin;
mod route;
mod ws;

use std::sync::Arc;

use simi_store::Store;

pub use audit::{
    AuditCloser, AuditOutcome, LOCAL_ACTOR, MIGRATIONS, prune_audit_before, record_audit,
    record_local_audit, record_system_audit,
};
pub use auth::{Actor, Authenticator, BoxFuture, Role, SESSION_COOKIE, Scope, session_cookie};
pub use error::{
    ApiError, DomainError, ErrorEnvelope, ErrorSituations, HttpError, Params, situations_of,
};
pub use instant::{CanonicalInstant, canonical_instant};
pub use openapi::Api;
pub use origin::origin_allowed;
pub use route::{AssistantClass, Audit, Auth, EventKind, Handler, RouteInfo, RouteSpec, Routes};
pub use ws::{
    CLOSE_FORBIDDEN, CLOSE_SERVER_ERROR, CLOSE_UNAUTHORIZED, SEND_DEADLINE, Socket, WsUpgrade,
};

#[doc(hidden)]
pub mod __private {
    pub use utoipa_axum::routes;
}

/// Wraps one function carrying `#[utoipa::path]` into a [`Handler`] for
/// [`Routes::route`]. Only the method the attribute declares reaches the
/// function. The calling crate needs `axum` and `utoipa` as dependencies.
#[macro_export]
macro_rules! handler {
    ($handler:path) => {
        $crate::Handler::__new($crate::__private::routes!($handler), $handler)
    };
}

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

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<ErrorSituations> {
    vec![situations_of::<crate::error::HttpError>()]
}
