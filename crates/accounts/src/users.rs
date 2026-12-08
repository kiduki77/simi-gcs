//! Signup and user management under `/api/auth/v1`. Anyone may ask for an
//! account; only an admin approves, rejects, or changes accounts, and the
//! gate audits each of those. A change to a user's role, password, or
//! existence ends that user's sessions at once, WebSockets included.

use std::net::SocketAddr;
use std::time::Instant;

use axum::Json;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use simi_store::Durability;
use simi_store::rusqlite::Transaction;
use utoipa::ToSchema;

use crate::error::AuthError;
use crate::password::{self, MAX_PASSWORD_CHARS, MIN_PASSWORD_CHARS};
use crate::routes::SmallJson;
use crate::session::SessionKey;
use crate::signup::{SignupFieldErrors, SignupRequest};
use crate::throttle::ClientNet;
use crate::{AccountRole, Accounts, db};

/// An account as the admin sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub role: AccountRole,
    /// The user must set a new password at next login.
    pub must_change: bool,
    pub name: String,
    pub organization: String,
    pub contact: String,
    /// RFC 3339, UTC.
    pub created_at: String,
}

/// A signup waiting for an admin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PendingSignup {
    pub id: i64,
    pub username: String,
    pub name: String,
    pub organization: String,
    pub contact: String,
    /// RFC 3339, UTC.
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UserDirectory {
    pub users: Vec<User>,
    pub signup_requests: Vec<PendingSignup>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserPatch {
    pub role: AccountRole,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PasswordReset {
    /// A temporary password the user must change at next login.
    pub password: String,
}

/// Sent to [`Accounts::signups`] subscribers when a signup request is
/// stored, for the admin inbox (G3-08).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignupNotice {
    pub request_id: i64,
    pub username: String,
}

const USER_ROLE: EventKind = EventKind::setting("accounts.user_role");
const USER_DELETE: EventKind = EventKind::setting("accounts.user_delete");
const SIGNUP_APPROVE: EventKind = EventKind::setting("accounts.signup_approve");
const SIGNUP_REJECT: EventKind = EventKind::setting("accounts.signup_reject");

const fn admin(kind: EventKind) -> RouteSpec {
    RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(kind),
        assistant: AssistantClass::Forbidden,
    }
}

/// Records whom the change was about in the change's transaction. The
/// gate's row for the same request holds only the path and the result.
fn audit_subject(
    tx: &Transaction<'_>,
    actor: &Actor,
    kind: EventKind,
    target: &str,
    username: &str,
    role: AccountRole,
) -> Result<(), AuthError> {
    let params = serde_json::json!({ "username": username, "role": role });
    Ok(simi_http::record_audit(tx, actor, kind, target, &params)?)
}

pub(crate) fn routes(routes: Routes<Accounts>) -> Routes<Accounts> {
    routes
        .route(
            simi_http::handler!(signup),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited(
                    "an anonymous request changes no account; the admin's approval or \
                     rejection is audited",
                ),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(list_users),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(simi_http::handler!(patch_user), admin(USER_ROLE))
        .route(
            simi_http::handler!(reset_password),
            admin(EventKind::setting("accounts.user_password_reset")),
        )
        .route(simi_http::handler!(delete_user), admin(USER_DELETE))
        .route(simi_http::handler!(approve_signup), admin(SIGNUP_APPROVE))
        .route(simi_http::handler!(reject_signup), admin(SIGNUP_REJECT))
}

impl Accounts {
    /// Ends sessions whose rows the caller's transaction just revoked. A
    /// read that started before the commit cannot bring one back, since
    /// each key is left as a tombstone.
    pub(crate) fn end_sessions(&self, keys: &[SessionKey]) {
        let now = Instant::now();
        for key in keys {
            self.inner.sessions.end(key, now);
        }
    }
}

fn user_id_of(actor: &Actor) -> Option<i64> {
    match actor {
        Actor::User { id, .. } => Some(*id),
        Actor::Service { .. } => None,
    }
}

/// Asks for an account. The answer is 201 whether or not the username is
/// taken, so the form cannot be used to find accounts; a request for a
/// taken name is dropped, and so is any request while the queue is full. A
/// later request for a name that already waits is dropped too, so nobody can
/// swap their own password into someone else's pending request.
#[utoipa::path(post, path = "/signup", request_body = SignupRequest, responses(
    (status = 201),
    (status = 422, description = "`invalid_signup`; `params` holds the field errors", body = SignupFieldErrors),
))]
async fn signup(
    State(accounts): State<Accounts>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    SmallJson(request): SmallJson<SignupRequest>,
) -> Result<StatusCode, AuthError> {
    let form = request.validate().map_err(AuthError::InvalidSignup)?;
    accounts
        .inner
        .throttle
        .lock()
        .expect("throttle lock")
        .begin_signup(ClientNet::of(peer.ip()), Instant::now())
        .map_err(|retry_after_s| AuthError::Locked { retry_after_s })?;
    let queued = accounts.queue_hash()?;
    let password = form.password.clone();
    let password_hash = accounts
        .hash(queued, move || password::hash(&password))
        .await;
    let stored = accounts
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            if db::username_exists(tx, &form.username)? {
                return Ok(None);
            }
            let Some(id) = db::queue_signup_request(tx, &form, &password_hash)? else {
                tracing::warn!("signup request dropped: too many requests are waiting");
                return Ok(None);
            };
            Ok::<_, AuthError>(Some(SignupNotice {
                request_id: id,
                username: form.username,
            }))
        })
        .await?;
    if let Some(notice) = stored {
        tracing::info!(request = notice.request_id, "signup requested");
        // No subscriber is not an error: the request waits in the table.
        let _ = accounts.inner.signups.send(notice);
    }
    Ok(StatusCode::CREATED)
}

#[utoipa::path(get, path = "/users", responses((status = 200, body = UserDirectory)))]
async fn list_users(State(accounts): State<Accounts>) -> Result<Json<UserDirectory>, AuthError> {
    Ok(Json(accounts.inner.store.read(db::directory).await?))
}

/// Changes the role. The user's sessions end, so they log in again with
/// the new role. The last admin cannot be made an operator.
#[utoipa::path(patch, path = "/users/{id}", params(("id" = i64, Path)), request_body = UserPatch,
    responses((status = 200, body = User)))]
async fn patch_user(
    State(accounts): State<Accounts>,
    actor: Actor,
    Path(id): Path<i64>,
    SmallJson(patch): SmallJson<UserPatch>,
) -> Result<Json<User>, AuthError> {
    let (user, ended) = accounts
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            let (user, ended) = db::set_role(tx, id, patch.role)?;
            let target = format!("users/{id}");
            audit_subject(tx, &actor, USER_ROLE, &target, &user.username, user.role)?;
            Ok::<_, AuthError>((user, ended))
        })
        .await?;
    accounts.end_sessions(&ended);
    Ok(Json(user))
}

/// Sets a temporary password and ends the user's sessions. The user must
/// change it at next login. Admins change their own password elsewhere.
#[utoipa::path(post, path = "/users/{id}/reset-password", params(("id" = i64, Path)),
    request_body = PasswordReset, responses((status = 204)))]
async fn reset_password(
    State(accounts): State<Accounts>,
    actor: Actor,
    Path(id): Path<i64>,
    SmallJson(reset): SmallJson<PasswordReset>,
) -> Result<StatusCode, AuthError> {
    if user_id_of(&actor) == Some(id) {
        return Err(AuthError::CannotResetSelf);
    }
    let length = reset.password.chars().count();
    if !(MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&length) {
        return Err(AuthError::WeakPassword);
    }
    let queued = accounts.queue_hash()?;
    let password_hash = accounts
        .hash(queued, move || password::hash(&reset.password))
        .await;
    let ended = accounts
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            db::reset_password(tx, id, &password_hash)
        })
        .await?;
    accounts.end_sessions(&ended);
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes the account and ends its sessions. The last admin stays.
#[utoipa::path(delete, path = "/users/{id}", params(("id" = i64, Path)), responses((status = 204)))]
async fn delete_user(
    State(accounts): State<Accounts>,
    actor: Actor,
    Path(id): Path<i64>,
) -> Result<StatusCode, AuthError> {
    let ended = accounts
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            let (user, ended) = db::delete_user(tx, id)?;
            let target = format!("users/{id}");
            audit_subject(tx, &actor, USER_DELETE, &target, &user.username, user.role)?;
            Ok::<_, AuthError>(ended)
        })
        .await?;
    accounts.end_sessions(&ended);
    Ok(StatusCode::NO_CONTENT)
}

/// Makes the request an operator account. A username taken since the
/// request came is refused with `username_taken` and the request stays.
#[utoipa::path(post, path = "/signup-requests/{id}/approve", params(("id" = i64, Path)),
    responses((status = 201, body = User)))]
async fn approve_signup(
    State(accounts): State<Accounts>,
    actor: Actor,
    Path(id): Path<i64>,
) -> Result<(StatusCode, Json<User>), AuthError> {
    let user = accounts
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            let user = db::approve_signup(tx, id)?;
            let target = format!("users/{}", user.id);
            audit_subject(
                tx,
                &actor,
                SIGNUP_APPROVE,
                &target,
                &user.username,
                user.role,
            )?;
            Ok::<_, AuthError>(user)
        })
        .await?;
    Ok((StatusCode::CREATED, Json(user)))
}

#[utoipa::path(post, path = "/signup-requests/{id}/reject", params(("id" = i64, Path)),
    responses((status = 204)))]
async fn reject_signup(
    State(accounts): State<Accounts>,
    actor: Actor,
    Path(id): Path<i64>,
) -> Result<StatusCode, AuthError> {
    accounts
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            let username = db::reject_signup(tx, id)?;
            let target = format!("signup-requests/{id}");
            audit_subject(
                tx,
                &actor,
                SIGNUP_REJECT,
                &target,
                &username,
                AccountRole::Operator,
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
