use std::pin::Pin;
use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::request::Parts;

use crate::error::{ApiError, HttpError};
use crate::route::Auth;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The session cookie the accounts crate sets. OpenAPI names it.
pub const SESSION_COOKIE: &str = "simi_session";

/// Ordered: a route that needs `Operator` admits an `Admin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    Operator,
    Admin,
}

/// What a service token may call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Studio attaches simulated vehicles (G5-19).
    SimAttach,
}

/// Who sent a request that passed its route's [`Auth`]. Handlers on
/// `Session` and `ServiceToken` routes take it as an extractor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    /// `id` is the accounts crate's `users.id`.
    User {
        id: i64,
        username: String,
        role: Role,
    },
    Service {
        name: String,
        scope: Scope,
    },
}

impl Actor {
    /// The `actor` column of an audit row.
    pub(crate) fn audit_name(actor: Option<&Actor>) -> String {
        match actor {
            Some(Actor::User { username, .. }) => format!("user:{username}"),
            Some(Actor::Service { name, .. }) => format!("service:{name}"),
            None => "anonymous".to_owned(),
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Actor {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        // Absent only when a handler on a Public route asks for an actor.
        parts
            .extensions
            .get::<Actor>()
            .cloned()
            .ok_or_else(|| HttpError::Status(axum::http::StatusCode::INTERNAL_SERVER_ERROR).into())
    }
}

/// Turns request credentials into an [`Actor`]. The accounts crate
/// implements it over its session cookie and service tokens.
pub trait Authenticator: Send + Sync + 'static {
    /// The actor behind the request's credentials, or `Ok(None)` when it
    /// carries none. `Err` refuses the request with that error, such as 403
    /// `password_change_required`.
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>>;

    /// Resolves when `actor`'s session or token stops being valid. An open
    /// WebSocket closes with 4401 then.
    fn session_ended(&self, actor: &Actor) -> BoxFuture<'static, ()>;
}

/// Checks the route's [`Auth`] and returns the actor the handler sees.
pub(crate) async fn authorize(
    auth: Auth,
    authenticator: &Arc<dyn Authenticator>,
    headers: &HeaderMap,
) -> Result<Option<Actor>, ApiError> {
    if auth == Auth::Public {
        return Ok(None);
    }
    let actor = authenticator.identify(headers).await?;
    match (auth, actor) {
        (_, None) => Err(HttpError::Unauthorized.into()),
        (Auth::Session(needed), Some(actor @ Actor::User { role, .. })) if role >= needed => {
            Ok(Some(actor))
        }
        (Auth::ServiceToken(needed), Some(actor @ Actor::Service { scope, .. }))
            if scope == needed =>
        {
            Ok(Some(actor))
        }
        _ => Err(HttpError::Forbidden.into()),
    }
}
