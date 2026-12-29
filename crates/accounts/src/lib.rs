//! Accounts, login, and sessions for every Simi product.
//!
//! A product opens its [`Store`], applies [`MIGRATIONS`] after
//! [`simi_http::MIGRATIONS`], builds one [`Accounts`], hands it to
//! [`simi_http::ApiContext`] as the [`Authenticator`], and nests
//! [`Accounts::routes`] under `/api/auth/v1`.
//!
//! A session is one cookie, [`SESSION_COOKIE`](simi_http::SESSION_COOKIE),
//! set `HttpOnly; SameSite=Strict; Path=/api` (and `Secure` when the server
//! speaks TLS). The value is 32 random bytes in hex; only its SHA-256 is
//! stored. A session ends after 8 h unused or 24 h after login.
//!
//! A request with an `Authorization` header is judged by its service token
//! alone (see [`service_token`]) and any session cookie it also carries is
//! ignored, so a token never yields a user and a cookie never yields a
//! service. A service token cannot hold a WebSocket open.
//!
//! The request path never waits on the store writer. A known session is
//! answered from memory, an unknown one from a reader connection. Every
//! [`RESYNC_EVERY`] a background task rereads the session rows: a session
//! revoked by another process, such as the account CLI, ends then and its
//! WebSockets close. The same task ends sessions past a lifetime, writes
//! back when each session was last used, and deletes dead rows. An open
//! WebSocket counts as use, so an operator watching a flight is not logged
//! out after 8 h; the 24 h limit still closes it.
//!
//! An admin changing a user's role or password, or deleting the user, ends
//! that user's sessions in this process at once. A user changing their own
//! password ends their other sessions.
//!
//! An account flagged `must_change` (after an admin or [`reset_password_locally`]
//! reset) may only read `/me`, change its password, and log out. Every other
//! route answers 403 `password_change_required` and a WebSocket closes with
//! 4403.

mod clock;
mod db;
mod error;
mod local;
mod password;
mod preferences;
mod routes;
pub mod service_token;
mod session;
mod signup;
mod throttle;
mod users;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Durability, MigrationSet, Store};
use tokio::sync::{Semaphore, SemaphorePermit, broadcast};
use utoipa::ToSchema;

pub use clock::{Clock, ManualClock};
pub use error::AuthError;
pub use local::{LocalResetError, reset_password_locally};
pub use preferences::{
    NoticeKind, NoticeKindPreferences, NoticeKindPreferencesPatch, NoticePreference,
    NoticePreferencePatch, NotificationPreferences, NotificationPreferencesPatch,
    NotificationSound, NotificationSoundPatch, PreferenceErrorCode, PreferenceField,
    PreferenceFieldError, PreferenceFieldErrors, PreferredBasemap, StartLocation, UiLanguage,
    UiTheme, UserPreferences, UserPreferencesPatch,
};
pub use routes::{FirstAdminRequest, FirstAdminStatus, LoginRequest, Me, PasswordChange};
pub use signup::{FieldError, FieldErrorCode, SignupField, SignupFieldErrors, SignupRequest};
pub use users::{PasswordReset, PendingSignup, SignupNotice, User, UserDirectory, UserPatch};

use session::{Lookup, SessionKey, SessionUser, Sessions, Token};
use throttle::LoginThrottle;

/// The `users`, `sessions`, `signup_requests`, `service_tokens`, and
/// `user_preferences` tables.
pub const MIGRATIONS: MigrationSet = simi_store::migrations!(
    "accounts",
    [
        "0001_users",
        "0002_sessions",
        "0003_signup_requests",
        "0004_service_tokens",
        "0005_user_preferences",
        "0006_studio_address",
        "0007_id_floors"
    ]
);

/// How often the server rereads the session rows in production.
pub const RESYNC_EVERY: Duration = Duration::from_secs(30);

/// A new hash takes 128 MiB while it runs, so only this many run at once.
const CONCURRENT_HASHES: usize = 2;
/// Hashes running or waiting. A request past this is refused with `locked`
/// rather than queued, so a flood of logins cannot pile up without bound.
const QUEUED_HASHES: usize = 16;
/// Signup notices a slow subscriber may fall behind by before it misses some.
const SIGNUP_NOTICES: usize = 64;

pub struct Config {
    /// The install token file (`var/install-token`). `POST /first-admin`
    /// needs its contents and deletes it once the admin exists. The binary
    /// or the installer writes it.
    pub install_token: PathBuf,
    /// Adds `Secure` to the cookie. Set it when the listener serves TLS.
    pub secure_cookie: bool,
    /// [`RESYNC_EVERY`] outside tests.
    pub resync_every: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountRole {
    Admin,
    Operator,
}

impl From<AccountRole> for Role {
    fn from(role: AccountRole) -> Role {
        match role {
            AccountRole::Admin => Role::Admin,
            AccountRole::Operator => Role::Operator,
        }
    }
}

/// Cheap to clone. Every clone shares the session cache and login limits.
#[derive(Clone)]
pub struct Accounts {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    config: Config,
    clock: Clock,
    sessions: Sessions,
    throttle: Mutex<LoginThrottle>,
    hash_queue: Semaphore,
    hashing: Semaphore,
    signups: broadcast::Sender<users::SignupNotice>,
}

impl Accounts {
    /// `store` must have [`MIGRATIONS`] applied. Starts the resync task on
    /// the current tokio runtime; it stops when the last clone is dropped.
    pub fn new(store: Store, config: Config) -> Accounts {
        Accounts::with_clock(store, config, Clock::System)
    }

    /// [`Accounts::new`] judging lifetimes and login limits by `clock`.
    pub fn with_clock(store: Store, config: Config, clock: Clock) -> Accounts {
        let every = config.resync_every;
        let inner = Arc::new(Inner {
            store,
            config,
            sessions: Sessions::new(clock.clone()),
            clock,
            throttle: Mutex::new(LoginThrottle::new()),
            hash_queue: Semaphore::new(QUEUED_HASHES),
            hashing: Semaphore::new(CONCURRENT_HASHES),
            signups: broadcast::Sender::new(SIGNUP_NOTICES),
        });
        tokio::spawn(resync_loop(Arc::downgrade(&inner), every));
        Accounts { inner }
    }

    /// Whether no admin exists yet, so `POST /first-admin` is open and the install token is the
    /// only way in.
    pub async fn first_admin_needed(&self) -> Result<bool, AuthError> {
        Ok(!self.inner.store.read(db::admin_exists).await?)
    }

    /// A notice for each signup request stored from now on.
    pub fn signups(&self) -> broadcast::Receiver<users::SignupNotice> {
        self.inner.signups.subscribe()
    }

    async fn session_user(&self, key: SessionKey) -> Result<SessionUser, AuthError> {
        let inner = &self.inner;
        match inner.sessions.lookup(&key, inner.clock.now()) {
            Lookup::Live(user) => return Ok(user),
            Lookup::Ended => return Err(AuthError::SessionExpired),
            Lookup::Unknown => {}
        }
        let read_key = key.clone();
        let stored = inner
            .store
            .read(move |conn| db::live_session(conn, &read_key))
            .await?
            .ok_or(AuthError::SessionExpired)?;
        match inner.sessions.admit(key, stored, inner.clock.now()) {
            Lookup::Live(user) => Ok(user),
            Lookup::Ended | Lookup::Unknown => Err(AuthError::SessionExpired),
        }
    }

    /// A service token in `Authorization` names its actor, whatever the
    /// route; the gate then refuses it where the route wants a user. Otherwise
    /// the session cookie's user, admitted by `admit`.
    fn identify_with<'a>(
        &'a self,
        headers: &HeaderMap,
        admit: fn(SessionUser) -> Result<Actor, AuthError>,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let bearer = service_token::bearer(headers);
        let token = Token::from_headers(headers);
        Box::pin(async move {
            match bearer {
                Ok(Some(hash)) => return Ok(Some(self.token_actor(hash).await?)),
                Ok(None) => {}
                Err(error) => return Err(error.into()),
            }
            let Some(token) = token else {
                return Ok(None);
            };
            let user = self.session_user(token.key()).await?;
            Ok(Some(admit(user)?))
        })
    }

    /// A place in the hashing queue, or `locked` for a second when it is
    /// full.
    fn queue_hash(&self) -> Result<SemaphorePermit<'_>, AuthError> {
        self.inner
            .hash_queue
            .try_acquire()
            .map_err(|_| AuthError::Locked { retry_after_s: 1 })
    }

    /// Runs `f` on the blocking pool once a hashing slot is free.
    async fn hash<T: Send + 'static>(
        &self,
        _queued: SemaphorePermit<'_>,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let _slot = self
            .inner
            .hashing
            .acquire()
            .await
            .expect("the hashing semaphore is never closed");
        tokio::task::spawn_blocking(f)
            .await
            .expect("password hashing does not panic")
    }
}

impl Authenticator for Accounts {
    /// An `Authorization` header: the service token's actor, or 401
    /// `service_token_invalid` for one that is malformed, unknown, revoked,
    /// or expired. Otherwise no cookie: `Ok(None)`, which the gate answers
    /// with 401 `unauthorized`. A cookie naming no live session: 401
    /// `session_expired`. Storage failure: 503 `storage_unavailable`.
    /// A user who must change their password: 403
    /// `password_change_required`.
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        self.identify_with(headers, |user| {
            if user.must_change {
                Err(AuthError::PasswordChangeRequired)
            } else {
                Ok(user.actor())
            }
        })
    }

    fn identify_own_account<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        self.identify_with(headers, |user| Ok(user.actor()))
    }

    /// Resolves when the session in the request's cookie ends: logout,
    /// revocation found by the resync, or a lifetime found by its sweep.
    /// Only that session's sockets close; the same user's other devices
    /// keep theirs.
    fn session_ended(&self, actor: &Actor, headers: &HeaderMap) -> BoxFuture<'static, ()> {
        match (actor, Token::from_headers(headers)) {
            (Actor::User { .. }, Some(token)) => self
                .inner
                .sessions
                .ended(&token.key(), self.inner.clock.now()),
            _ => Box::pin(std::future::ready(())),
        }
    }
}

async fn resync_loop(inner: Weak<Inner>, every: Duration) {
    let mut ticks = tokio::time::interval(every);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
        ticks.tick().await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        if let Err(error) = resync(&inner).await {
            tracing::warn!(?error, "session resync failed, retrying next tick");
        }
    }
}

async fn resync(inner: &Inner) -> Result<(), AuthError> {
    let now = inner.clock.now();
    inner.sessions.sweep(now);
    inner.throttle.lock().expect("throttle lock").prune(now);
    let live = inner.sessions.live(now);
    if !live.is_empty() {
        let keys: Vec<SessionKey> = live.iter().map(|entry| entry.key.clone()).collect();
        let current = inner
            .store
            .read(move |conn| db::unrevoked_users(conn, &keys))
            .await?;
        for entry in &live {
            match current.get(&entry.key) {
                None => {
                    tracing::info!(user = entry.user.id, "session revoked elsewhere, ending it");
                    inner.sessions.end(&entry.key, now);
                }
                Some(user) if *user != entry.user => {
                    inner.sessions.refresh(&entry.key, user.clone());
                }
                Some(_) => {}
            }
        }
    }
    let now_ms = session::unix_ms(inner.clock.wall());
    inner
        .store
        .write(Durability::Normal, move |tx| {
            db::record_use_and_purge(tx, &live, now_ms)
        })
        .await
}

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![simi_http::situations_of::<crate::error::AuthError>()]
}
