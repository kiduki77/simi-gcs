//! `/api/auth/v1`. Login and the first admin are public; the install token
//! and the login limits are what stand in their way, including against a
//! DNS rebinding page (see [`simi_http::Authenticator`]).

use std::net::SocketAddr;

use axum::Json;
use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequest, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, EventKind, HttpError, RouteSpec, Routes,
};
use simi_store::Durability;
use subtle::ConstantTimeEq;
use utoipa::ToSchema;

use crate::error::AuthError;
use crate::password::{self, MAX_PASSWORD_CHARS, MIN_PASSWORD_CHARS};
use crate::session::{SessionUser, Token, unix_ms};
use crate::throttle::ClientNet;
use crate::{AccountRole, Accounts, db};

pub(crate) const MAX_USERNAME_CHARS: usize = 64;
/// Request bodies on these routes are a few short text fields.
const MAX_BODY_BYTES: usize = 8 * 1024;
/// 128 bits as hex. A shorter token file is refused, since it is the only
/// thing standing between the LAN and the first admin.
const MIN_INSTALL_TOKEN_CHARS: usize = 32;

const LOGIN: EventKind = EventKind::setting("accounts.login");
const FIRST_ADMIN: EventKind = EventKind::setting("accounts.first_admin");

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FirstAdminRequest {
    pub username: String,
    pub password: String,
    /// The contents of the install token file.
    pub install_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PasswordChange {
    pub current_password: String,
    pub new_password: String,
}

/// Whether the login screen should offer to create the first admin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FirstAdminStatus {
    pub needed: bool,
}

/// The logged-in user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Me {
    pub id: i64,
    pub username: String,
    pub role: AccountRole,
    /// The user must set a new password before anything else (G3-02).
    pub must_change: bool,
}

impl From<SessionUser> for Me {
    fn from(user: SessionUser) -> Me {
        Me {
            id: user.id,
            username: user.username,
            role: user.role,
            must_change: user.must_change,
        }
    }
}

/// A JSON body of at most [`MAX_BODY_BYTES`], refused with 413
/// `payload_too_large` before more is buffered.
pub(crate) struct SmallJson<T>(pub(crate) T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for SmallJson<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let (parts, body) = request.into_parts();
        let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
            .await
            .map_err(|_| {
                ApiError::from(HttpError::Status(StatusCode::PAYLOAD_TOO_LARGE)).into_response()
            })?;
        let Json(value) =
            Json::<T>::from_request(Request::from_parts(parts, Body::from(bytes)), state)
                .await
                .map_err(IntoResponse::into_response)?;
        Ok(SmallJson(value))
    }
}

impl Accounts {
    /// The routes to nest under `/api/auth/v1`. The server must be served
    /// with `into_make_service_with_connect_info::<SocketAddr>()`, since
    /// login limits count failures per client address; without it `/login`
    /// answers 500.
    pub fn routes(&self) -> Routes {
        let public_write = RouteSpec {
            auth: Auth::Public,
            audit: Audit::NotAudited(
                "a row per failed attempt would be a write flood; a success is audited \
                 in the transaction that creates its session",
            ),
            assistant: AssistantClass::Forbidden,
        };
        let session = Routes::new()
            .route(simi_http::handler!(login), public_write)
            .route(
                simi_http::handler!(logout),
                RouteSpec {
                    auth: Auth::OwnAccount,
                    audit: Audit::Audited(EventKind::setting("accounts.logout")),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .route(
                simi_http::handler!(me),
                RouteSpec {
                    auth: Auth::OwnAccount,
                    audit: Audit::NotAudited("read only"),
                    assistant: AssistantClass::Read,
                },
            )
            .route(
                simi_http::handler!(change_password),
                RouteSpec {
                    auth: Auth::OwnAccount,
                    audit: Audit::Audited(EventKind::setting("accounts.password_change")),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .route(
                simi_http::handler!(first_admin_status),
                RouteSpec {
                    auth: Auth::Public,
                    audit: Audit::NotAudited("read only"),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .route(simi_http::handler!(create_first_admin), public_write);
        crate::preferences::routes(crate::users::routes(session)).with_state(self.clone())
    }

    fn logged_in(&self, status: StatusCode, token: &Token, user: SessionUser) -> Response {
        let cookie = token.set_cookie(self.inner.config.secure_cookie);
        (status, [(header::SET_COOKIE, cookie)], Json(Me::from(user))).into_response()
    }

    /// Writes the session and its audit row in one transaction.
    async fn issue_session(
        &self,
        user_id: i64,
        verified_hash: String,
        peer: SocketAddr,
    ) -> Result<(Token, SessionUser), AuthError> {
        let token = Token::generate();
        let key = token.key();
        let write_key = key.clone();
        let now_ms = unix_ms(self.inner.clock.wall());
        let user = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let user = db::insert_session(tx, &write_key, user_id, &verified_hash, now_ms)?;
                simi_http::record_audit(
                    tx,
                    &user.actor(),
                    LOGIN,
                    &format!("users/{}", user.id),
                    &serde_json::json!({ "address": peer.ip().to_string() }),
                )?;
                Ok::<_, AuthError>(user)
            })
            .await?;
        self.inner
            .sessions
            .insert_new(key, user.clone(), self.inner.clock.now());
        Ok((token, user))
    }
}

/// Logs in and sets the session cookie. Unknown usernames and wrong
/// passwords get the same answer in the same time.
#[utoipa::path(post, path = "/login", request_body = LoginRequest, responses((status = 200, body = Me)))]
async fn login(
    State(accounts): State<Accounts>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    SmallJson(request): SmallJson<LoginRequest>,
) -> Result<Response, AuthError> {
    // No account can have a name that fails the rules, so such a login is
    // refused without spending a hash or a count on it.
    let username = parse_username(&request.username).map_err(|_| AuthError::InvalidCredentials)?;
    let lookup_name = username.clone();
    let candidate = accounts
        .inner
        .store
        .read(move |conn| db::login_candidate(conn, &lookup_name))
        .await?;
    let queued = accounts.queue_hash()?;
    let stored_hash = candidate.as_ref().map(|(_, hash)| hash.as_str());
    let attempt = accounts
        .inner
        .throttle
        .lock()
        .expect("throttle lock")
        .begin(
            &username,
            ClientNet::of(peer.ip()),
            stored_hash,
            accounts.inner.clock.now(),
        )
        .map_err(|retry_after_s| AuthError::Locked { retry_after_s })?;
    let password = request.password;
    let verified = accounts
        .hash(queued, move || match candidate {
            Some((user, stored)) if password.chars().count() <= MAX_PASSWORD_CHARS => {
                password::verify(&password, &stored).then_some((user, stored))
            }
            _ => {
                password::spend_verification_cost(&password);
                None
            }
        })
        .await;
    let Some((user, verified_hash)) = verified else {
        return Err(AuthError::InvalidCredentials);
    };
    accounts
        .inner
        .throttle
        .lock()
        .expect("throttle lock")
        .succeeded(&attempt);
    let (token, user) = accounts.issue_session(user.id, verified_hash, peer).await?;
    tracing::info!(user = user.id, "logged in");
    Ok(accounts.logged_in(StatusCode::OK, &token, user))
}

/// Ends the caller's session and clears the cookie.
#[utoipa::path(post, path = "/logout", responses((status = 204)))]
async fn logout(
    State(accounts): State<Accounts>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let key = Token::from_headers(&headers)
        .ok_or(AuthError::SessionExpired)?
        .key();
    accounts
        .inner
        .sessions
        .end(&key, accounts.inner.clock.now());
    accounts
        .inner
        .store
        .write(Durability::Critical, move |tx| db::revoke_session(tx, &key))
        .await?;
    let cookie = Token::clear_cookie(accounts.inner.config.secure_cookie);
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}

#[utoipa::path(get, path = "/me", responses((status = 200, body = Me)))]
async fn me(State(accounts): State<Accounts>, actor: Actor) -> Result<Json<Me>, AuthError> {
    let Actor::User { id, .. } = actor else {
        return Err(AuthError::SessionExpired);
    };
    let user = accounts
        .inner
        .store
        .read(move |conn| db::user_by_id(conn, id))
        .await?
        .ok_or(AuthError::SessionExpired)?;
    Ok(Json(user.into()))
}

/// Changes the caller's password and clears `must_change`. The caller's
/// other sessions end; this one goes on. Wrong current passwords count
/// toward the same limits as failed logins.
#[utoipa::path(post, path = "/me/password", request_body = PasswordChange, responses((status = 200, body = Me)))]
async fn change_password(
    State(accounts): State<Accounts>,
    actor: Actor,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    SmallJson(change): SmallJson<PasswordChange>,
) -> Result<Json<Me>, AuthError> {
    let Actor::User { id, username, .. } = actor else {
        return Err(AuthError::SessionExpired);
    };
    let key = Token::from_headers(&headers)
        .ok_or(AuthError::SessionExpired)?
        .key();
    let PasswordChange {
        current_password,
        new_password,
    } = change;
    if new_password == current_password {
        return Err(AuthError::PasswordUnchanged);
    }
    let length = new_password.chars().count();
    if !(MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&length) {
        return Err(AuthError::WeakPassword);
    }
    let stored = accounts
        .inner
        .store
        .read(move |conn| db::password_hash_of(conn, id))
        .await?
        .ok_or(AuthError::SessionExpired)?;
    let queued = accounts.queue_hash()?;
    let attempt = accounts
        .inner
        .throttle
        .lock()
        .expect("throttle lock")
        .begin(
            &username,
            ClientNet::of(peer.ip()),
            Some(&stored),
            accounts.inner.clock.now(),
        )
        .map_err(|retry_after_s| AuthError::Locked { retry_after_s })?;
    let verified_hash = stored.clone();
    let new_hash = accounts
        .hash(queued, move || {
            (current_password.chars().count() <= MAX_PASSWORD_CHARS
                && password::verify(&current_password, &stored))
            .then(|| password::hash(&new_password))
        })
        .await
        .ok_or(AuthError::CurrentPasswordIncorrect)?;
    accounts
        .inner
        .throttle
        .lock()
        .expect("throttle lock")
        .succeeded(&attempt);
    let keep = key.clone();
    let (user, ended) = accounts
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            db::change_own_password(tx, id, &verified_hash, &new_hash, &keep)
        })
        .await?;
    accounts.end_sessions(&ended);
    accounts.inner.sessions.refresh(&key, user.clone());
    tracing::info!(user = id, "password changed");
    Ok(Json(user.into()))
}

#[utoipa::path(get, path = "/first-admin", responses((status = 200, body = FirstAdminStatus)))]
async fn first_admin_status(
    State(accounts): State<Accounts>,
) -> Result<Json<FirstAdminStatus>, AuthError> {
    Ok(Json(FirstAdminStatus {
        needed: accounts.first_admin_needed().await?,
    }))
}

/// Creates the first admin, only while there is none, and logs them in.
/// Of concurrent requests exactly one succeeds. The install token file is
/// deleted afterwards.
#[utoipa::path(post, path = "/first-admin", request_body = FirstAdminRequest, responses((status = 201, body = Me)))]
async fn create_first_admin(
    State(accounts): State<Accounts>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    SmallJson(request): SmallJson<FirstAdminRequest>,
) -> Result<Response, AuthError> {
    let inner = &accounts.inner;
    if inner.store.read(db::admin_exists).await? {
        return Err(AuthError::FirstAdminExists);
    }
    if !install_token_matches(&inner.config.install_token, &request.install_token).await {
        return Err(AuthError::InstallTokenInvalid);
    }
    let username = parse_username(&request.username)?;
    let password = request.password;
    let length = password.chars().count();
    if !(MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&length) {
        return Err(AuthError::WeakPassword);
    }
    let queued = accounts.queue_hash()?;
    let password_hash = accounts
        .hash(queued, move || password::hash(&password))
        .await;
    let token = Token::generate();
    let key = token.key();
    let write_key = key.clone();
    let now_ms = unix_ms(inner.clock.wall());
    let user = inner
        .store
        .write(Durability::Critical, move |tx| {
            let user = db::insert_first_admin(tx, &username, &password_hash, &write_key, now_ms)?;
            simi_http::record_audit(
                tx,
                &user.actor(),
                FIRST_ADMIN,
                &format!("users/{}", user.id),
                &serde_json::json!({ "address": peer.ip().to_string() }),
            )?;
            Ok::<_, AuthError>(user)
        })
        .await?;
    inner
        .sessions
        .insert_new(key, user.clone(), inner.clock.now());
    retire_install_token(&inner.config.install_token).await;
    tracing::info!(user = user.id, "first admin created");
    Ok(accounts.logged_in(StatusCode::CREATED, &token, user))
}

/// 1 to 64 characters after trimming, with no control or invisible
/// formatting characters, so two names that look the same are the same.
fn parse_username(raw: &str) -> Result<String, AuthError> {
    let username = raw.trim();
    let length = username.chars().count();
    if length == 0
        || length > MAX_USERNAME_CHARS
        || username.chars().any(|c| c.is_control() || is_invisible(c))
    {
        return Err(AuthError::InvalidUsername);
    }
    Ok(username.to_owned())
}

/// Unicode's format characters (category Cf: zero-width spaces and joiners,
/// direction marks and overrides, the BOM, tags) and the line and paragraph
/// separators.
pub(crate) fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

async fn install_token_matches(path: &std::path::Path, candidate: &str) -> bool {
    let expected = match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::error!(%error, path = %path.display(), "install token unreadable");
            }
            return false;
        }
    };
    let expected = expected.trim();
    if expected.len() < MIN_INSTALL_TOKEN_CHARS {
        tracing::error!(
            path = %path.display(),
            "install token shorter than {MIN_INSTALL_TOKEN_CHARS} characters, refused; write a new one"
        );
        return false;
    }
    bool::from(expected.as_bytes().ct_eq(candidate.trim().as_bytes()))
}

/// The token is useless once an admin exists, since the existence check
/// comes first, but a token left on disk is still a secret lying around.
async fn retire_install_token(path: &std::path::Path) {
    if let Err(error) = tokio::fs::remove_file(path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::error!(%error, path = %path.display(), "install token not deleted, delete it by hand");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames_with_invisible_or_control_characters_are_refused() {
        assert_eq!(parse_username("  pilot "), Ok("pilot".to_owned()));
        assert_eq!(parse_username("조종사"), Ok("조종사".to_owned()));
        for bad in [
            "",
            "   ",
            "pi\u{200B}lot",
            "pilot\u{200D}",
            "\u{FEFF}pilot",
            "pi\u{202E}tol",
            "pilot\u{E0041}",
            "pi\nlot",
            &"a".repeat(65),
        ] {
            assert_eq!(
                parse_username(bad),
                Err(AuthError::InvalidUsername),
                "{bad:?}"
            );
        }
        assert!(parse_username(&"가".repeat(64)).is_ok());
    }
}
