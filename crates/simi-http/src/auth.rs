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

/// The value of the first [`SESSION_COOKIE`] cookie, the one a session is read from. An
/// [`Authenticator`] and anything that passes the session on read it here, so both mean the same
/// cookie.
pub fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == SESSION_COOKIE)
        .map(|(_, value)| value)
}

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
///
/// The Origin check lets a write without `Origin` through. That is safe
/// only while an implementation keeps these true:
///
/// - A user session rides only in the [`SESSION_COOKIE`] cookie, set
///   `SameSite=Strict`, so a foreign page cannot make the browser send it.
/// - A service token rides only in an `Authorization: Bearer` header, which
///   a browser never adds on its own.
/// - No GET or HEAD route changes state, since reads are not Origin checked.
///
/// The check compares `Origin` with `Host` (or the URI authority) and
/// ignores `X-Forwarded-Host`. A DNS rebinding page shares the host it
/// names, so it passes. It still has no session cookie for that name, so it
/// reaches only `Auth::Public` routes such as `/login` and `/first-admin`,
/// and those must hold up on their own (login rate limit, install token).
pub trait Authenticator: Send + Sync + 'static {
    /// The actor behind the request's credentials, or `Ok(None)` when it
    /// carries none. `Err` refuses the request with that error, such as 403
    /// `password_change_required`.
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>>;

    /// Like [`identify`](Authenticator::identify), but admits a user who
    /// must change their password first. The gate calls it only for
    /// [`Auth::OwnAccount`] routes.
    fn identify_own_account<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        self.identify(headers)
    }

    /// Resolves when the session or token that `headers` carry, and that
    /// [`identify`](Authenticator::identify) found to be `actor`, stops
    /// being valid. An open WebSocket closes with 4401 then. The future is
    /// held for as long as the socket is open and dropped when it closes.
    fn session_ended(&self, actor: &Actor, headers: &HeaderMap) -> BoxFuture<'static, ()>;
}

/// Checks the route's [`Auth`] and returns the actor the handler sees.
pub(crate) async fn authorize(
    auth: Auth,
    authenticator: &Arc<dyn Authenticator>,
    headers: &HeaderMap,
) -> Result<Option<Actor>, ApiError> {
    let actor = match auth {
        Auth::Public => return Ok(None),
        Auth::OwnAccount => authenticator.identify_own_account(headers).await?,
        Auth::Session(_) | Auth::ServiceToken(_) => authenticator.identify(headers).await?,
    };
    match (auth, actor) {
        (_, None) => Err(HttpError::Unauthorized.into()),
        (Auth::Session(needed), Some(actor @ Actor::User { role, .. })) if role >= needed => {
            Ok(Some(actor))
        }
        (Auth::OwnAccount, Some(actor @ Actor::User { .. })) => Ok(Some(actor)),
        (Auth::ServiceToken(needed), Some(actor @ Actor::Service { scope, .. }))
            if scope == needed =>
        {
            Ok(Some(actor))
        }
        _ => Err(HttpError::Forbidden.into()),
    }
}
