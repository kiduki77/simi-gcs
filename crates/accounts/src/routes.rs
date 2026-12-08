//! `/api/auth/v1`. Login and the first admin are public; the install token
//! and the login limits are what stand in their way, including against a
//! DNS rebinding page (see [`simi_http::Authenticator`]).

use std::net::SocketAddr;
use std::time::{Instant, SystemTime};

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use simi_store::Durability;
use subtle::ConstantTimeEq;
use utoipa::ToSchema;

use crate::error::AuthError;
use crate::password::{self, MAX_PASSWORD_CHARS, MIN_PASSWORD_CHARS};
use crate::session::{SessionUser, Token, unix_ms};
use crate::{AccountRole, Accounts, db};

const MAX_USERNAME_CHARS: usize = 64;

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

impl Accounts {
    /// The routes to nest under `/api/auth/v1`. The server must be served
    /// with `into_make_service_with_connect_info::<SocketAddr>()`, since
    /// login limits count failures per client address; without it `/login`
    /// answers 500.
    pub fn routes(&self) -> Routes {
        // Unauthenticated writes leave no audit row: one row per attempt
        // would let anyone on the network queue writes on the store writer.
        let public_write = RouteSpec {
            auth: Auth::Public,
            audit: Audit::NotAudited("unauthenticated, a row per attempt would be a write flood"),
            assistant: AssistantClass::Forbidden,
        };
        Routes::new()
            .route(simi_http::handler!(login), public_write)
            .route(
                simi_http::handler!(logout),
                RouteSpec {
                    auth: Auth::Session(Role::Operator),
                    audit: Audit::Audited(EventKind::setting("accounts.logout")),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .route(
                simi_http::handler!(me),
                RouteSpec {
                    auth: Auth::Session(Role::Operator),
                    audit: Audit::NotAudited("read only"),
                    assistant: AssistantClass::Read,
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
            .route(simi_http::handler!(create_first_admin), public_write)
            .with_state(self.clone())
    }

    fn logged_in(&self, status: StatusCode, token: &Token, user: SessionUser) -> Response {
        let cookie = token.set_cookie(self.inner.config.secure_cookie);
        (status, [(header::SET_COOKIE, cookie)], Json(Me::from(user))).into_response()
    }

    async fn issue_session(&self, user: SessionUser) -> Result<Token, AuthError> {
        let token = Token::generate();
        let key = token.key();
        let write_key = key.clone();
        let user_id = user.id;
        let now_ms = unix_ms(SystemTime::now());
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                db::insert_session(tx, &write_key, user_id, now_ms)
            })
            .await?;
        self.inner.sessions.insert_new(key, user, Instant::now());
        Ok(token)
    }
}

/// Logs in and sets the session cookie. Unknown usernames and wrong
/// passwords get the same answer in the same time.
#[utoipa::path(post, path = "/login", request_body = LoginRequest, responses((status = 200, body = Me)))]
async fn login(
    State(accounts): State<Accounts>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(request): Json<LoginRequest>,
) -> Result<Response, AuthError> {
    let username = request.username.trim().to_owned();
    let address = peer.ip();
    let throttle = &accounts.inner.throttle;
    let retry_after_s =
        throttle
            .lock()
            .expect("throttle lock")
            .retry_after_s(&username, address, Instant::now());
    if retry_after_s > 0 {
        return Err(AuthError::Locked { retry_after_s });
    }
    let lookup_name = username.clone();
    let candidate = accounts
        .inner
        .store
        .read(move |conn| db::login_candidate(conn, &lookup_name))
        .await?;
    let password = request.password;
    let verified = accounts
        .hashing(move || match candidate {
            Some((user, stored)) if password.chars().count() <= MAX_PASSWORD_CHARS => {
                password::verify(&password, &stored).then_some(user)
            }
            _ => {
                password::spend_verification_cost(&password);
                None
            }
        })
        .await;
    let Some(user) = verified else {
        throttle
            .lock()
            .expect("throttle lock")
            .note_failure(&username, address, Instant::now());
        return Err(AuthError::InvalidCredentials);
    };
    throttle
        .lock()
        .expect("throttle lock")
        .note_success(&username);
    let token = accounts.issue_session(user.clone()).await?;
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
    accounts.inner.sessions.end(&key, Instant::now());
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

#[utoipa::path(get, path = "/first-admin", responses((status = 200, body = FirstAdminStatus)))]
async fn first_admin_status(
    State(accounts): State<Accounts>,
) -> Result<Json<FirstAdminStatus>, AuthError> {
    let exists = accounts.inner.store.read(db::admin_exists).await?;
    Ok(Json(FirstAdminStatus { needed: !exists }))
}

/// Creates the first admin, only while there is none, and logs them in.
/// Of concurrent requests exactly one succeeds. The install token file is
/// deleted afterwards.
#[utoipa::path(post, path = "/first-admin", request_body = FirstAdminRequest, responses((status = 201, body = Me)))]
async fn create_first_admin(
    State(accounts): State<Accounts>,
    Json(request): Json<FirstAdminRequest>,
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
    let password_hash = accounts.hashing(move || password::hash(&password)).await;
    let token = Token::generate();
    let key = token.key();
    let write_key = key.clone();
    let now_ms = unix_ms(SystemTime::now());
    let user = inner
        .store
        .write(Durability::Critical, move |tx| {
            db::insert_first_admin(tx, &username, &password_hash, &write_key, now_ms)
        })
        .await?;
    inner.sessions.insert_new(key, user.clone(), Instant::now());
    retire_install_token(&inner.config.install_token).await;
    tracing::info!(user = user.id, "first admin created");
    Ok(accounts.logged_in(StatusCode::CREATED, &token, user))
}

fn parse_username(raw: &str) -> Result<String, AuthError> {
    let username = raw.trim();
    let length = username.chars().count();
    if length == 0 || length > MAX_USERNAME_CHARS || username.chars().any(char::is_control) {
        return Err(AuthError::InvalidUsername);
    }
    Ok(username.to_owned())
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
    !expected.is_empty() && bool::from(expected.as_bytes().ct_eq(candidate.trim().as_bytes()))
}

/// The token is useless once an admin exists, since the existence check
/// comes first, so a failed delete is only logged.
async fn retire_install_token(path: &std::path::Path) {
    if let Err(error) = tokio::fs::remove_file(path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, path = %path.display(), "install token not deleted");
    }
}
