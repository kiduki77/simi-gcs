//! Service tokens: what a paired Simi Studio sends instead of a session.
//!
//! A token rides only in `Authorization: Bearer`, so a browser never sends
//! one on its own. Its value is `simi_st_` and 32 random bytes in hex. The
//! table keeps only its SHA-256. A token always names an actor
//! [`Actor::Service`], never [`Actor::User`], so the gate refuses it on every
//! `Auth::Session` route. Every check reads the table, so a revoke takes
//! effect on the next request.
//!
//! A token is issued only by pairing (the studio-link listener in the GCS
//! assembly) and is pinned to the certificate fingerprint of the Studio
//! that paired. The listener checks that pin with [`Accounts::bearer_peer`];
//! this crate stores it.

use std::net::SocketAddr;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes, Scope};
use simi_store::rusqlite::{self, Connection, OptionalExtension, Row, Transaction};
use simi_store::{ConstraintKind, Durability, StoreError};
use utoipa::ToSchema;

use crate::Accounts;
use crate::error::AuthError;
use crate::session::unix_ms;

const PREFIX: &str = "simi_st_";
const SECRET_BYTES: usize = 32;
const MAX_NAME_CHARS: usize = 64;

const ISSUE: EventKind = EventKind::setting("accounts.service_token.issue");
const REVOKE: EventKind = EventKind::setting("accounts.service_token.revoke");

const COLUMNS: &str =
    "id, name, scope, peer_fingerprint, created_by, created_at, expires_at, revoked_at";

/// What a token may call. Only `sim_attach` exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenScope {
    SimAttach,
}

impl From<TokenScope> for Scope {
    fn from(scope: TokenScope) -> Scope {
        match scope {
            TokenScope::SimAttach => Scope::SimAttach,
        }
    }
}

impl TokenScope {
    fn column(self) -> &'static str {
        match self {
            TokenScope::SimAttach => "sim_attach",
        }
    }
}

/// A token as the security screen lists it. Never carries the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServiceToken {
    pub id: i64,
    /// Audit rows name the caller `service:<name>`.
    pub name: String,
    pub scope: TokenScope,
    /// Hex SHA-256 of the paired Studio's certificate.
    pub peer_fingerprint: String,
    /// The audit name of the admin whose pairing code issued it.
    pub created_by: String,
    pub created_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    pub revoked_at_ms: Option<i64>,
}

/// What pairing asks to issue.
#[derive(Debug, Clone)]
pub struct NewServiceToken {
    pub name: String,
    pub scope: TokenScope,
    pub peer_fingerprint: String,
    /// Where the Studio takes rehearsals: the pairing connection's IP with the port the Studio
    /// announced. `None` when it announced none.
    pub studio_addr: Option<SocketAddr>,
}

/// The Studio a rehearsal goes to: the newest live `sim_attach` pairing whose Studio announced
/// its rehearsal listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedStudio {
    pub name: String,
    /// Hex SHA-256 of the Studio's certificate.
    pub peer_fingerprint: String,
    /// The pairing connection's address with the announced port. IPv6 is `[::1]:port`.
    pub addr: SocketAddr,
}

/// The bearer value. Exists only between issue and the pairing response.
/// `Debug` does not print it.
pub struct TokenSecret(String);

impl TokenSecret {
    fn generate() -> TokenSecret {
        let mut bytes = [0u8; SECRET_BYTES];
        getrandom::fill(&mut bytes).expect("the OS random source is available");
        TokenSecret(format!("{PREFIX}{}", hex::encode(bytes)))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for TokenSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenSecret(..)")
    }
}

/// A token just issued and the value to hand to the Studio once.
#[derive(Debug)]
pub struct IssuedToken {
    pub token: ServiceToken,
    pub secret: TokenSecret,
    /// Earlier live tokens of the same Studio, revoked by this issue.
    pub replaced: Vec<i64>,
}

/// Hex SHA-256 of a bearer value: the `hash` column.
pub(crate) struct TokenHash(String);

impl TokenHash {
    fn of(secret: &str) -> TokenHash {
        TokenHash(hex::encode(Sha256::digest(secret.as_bytes())))
    }
}

/// The request's bearer token, `Ok(None)` without an `Authorization`
/// header, and `Err` for one that is not `Bearer simi_st_...`.
pub(crate) fn bearer(headers: &HeaderMap) -> Result<Option<TokenHash>, AuthError> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(AuthError::ServiceTokenInvalid);
    }
    let secret = value
        .to_str()
        .ok()
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|secret| secret.starts_with(PREFIX))
        .ok_or(AuthError::ServiceTokenInvalid)?;
    Ok(Some(TokenHash::of(secret)))
}

impl Accounts {
    /// Issues a token in one transaction with its audit row, revoking any
    /// live token pinned to the same Studio certificate, each with its own
    /// `revoke` row. `issuer` is the admin whose pairing code the Studio
    /// proved; one who has since lost the role or the account issues
    /// nothing.
    pub async fn issue_service_token(
        &self,
        issuer: &Actor,
        new: NewServiceToken,
    ) -> Result<IssuedToken, AuthError> {
        let name = parse_name(&new.name)?;
        let secret = TokenSecret::generate();
        let hash = TokenHash::of(secret.expose());
        let issuer = issuer.clone();
        let now_ms = unix_ms(self.inner.clock.wall());
        let (token, replaced) = self
            .inner
            .store
            .write(Durability::Critical, move |tx| {
                if !is_admin(tx, &issuer)? {
                    return Err(AuthError::IssuerNotAdmin);
                }
                let revoked = revoke_pinned(tx, &new.peer_fingerprint, now_ms)?;
                let replaced: Vec<i64> = revoked.iter().map(|(id, _)| *id).collect();
                let token = insert(tx, &name, &hash, &new, &issuer, now_ms)?;
                simi_http::record_audit(
                    tx,
                    &issuer,
                    ISSUE,
                    &format!("service_tokens/{}", token.id),
                    &serde_json::json!({
                        "name": token.name,
                        "scope": token.scope,
                        "peer_fingerprint": token.peer_fingerprint,
                        "replaced": replaced,
                    }),
                )?;
                for (id, name) in &revoked {
                    simi_http::record_audit(
                        tx,
                        &issuer,
                        REVOKE,
                        &format!("service_tokens/{id}"),
                        &serde_json::json!({ "name": name, "replaced_by": token.id }),
                    )?;
                }
                Ok::<_, AuthError>((token, replaced))
            })
            .await?;
        tracing::info!(id = token.id, name = %token.name, "service token issued");
        Ok(IssuedToken {
            token,
            secret,
            replaced,
        })
    }

    /// The certificate fingerprint the request's bearer token is pinned to,
    /// or `None` when it carries no token or one that is not live.
    pub async fn bearer_peer(&self, headers: &HeaderMap) -> Result<Option<String>, AuthError> {
        let Some(hash) = bearer(headers).ok().flatten() else {
            return Ok(None);
        };
        Ok(self
            .live_token(hash)
            .await?
            .map(|token| token.peer_fingerprint))
    }

    pub(crate) async fn token_actor(&self, hash: TokenHash) -> Result<Actor, AuthError> {
        let token = self
            .live_token(hash)
            .await?
            .ok_or(AuthError::ServiceTokenInvalid)?;
        Ok(Actor::Service {
            name: token.name,
            scope: token.scope.into(),
        })
    }

    /// The name of a live service token pinned to the certificate with this fingerprint
    /// (lowercase hex sha256 of its DER): not revoked and not expired.
    pub async fn live_studio(&self, fingerprint_hex: &str) -> Result<Option<String>, AuthError> {
        let now_ms = unix_ms(self.inner.clock.wall());
        let fingerprint = fingerprint_hex.to_owned();
        let tokens = self
            .inner
            .store
            .read(move |conn| pinned_to(conn, &fingerprint))
            .await?;
        Ok(tokens
            .into_iter()
            .find(|token| {
                token.revoked_at_ms.is_none() && token.expires_at_ms.is_none_or(|at| at > now_ms)
            })
            .map(|token| token.name))
    }

    async fn live_token(&self, hash: TokenHash) -> Result<Option<ServiceToken>, AuthError> {
        let now_ms = unix_ms(self.inner.clock.wall());
        let token = self
            .inner
            .store
            .read(move |conn| by_hash(conn, &hash))
            .await?;
        Ok(token.filter(|token| {
            token.revoked_at_ms.is_none() && token.expires_at_ms.is_none_or(|at| at > now_ms)
        }))
    }

    /// The newest live pairing with an address, or `None` when no live pairing has one.
    pub async fn paired_studio(&self) -> Result<Option<PairedStudio>, AuthError> {
        let now_ms = unix_ms(self.inner.clock.wall());
        let row: Option<(String, String, String)> = self
            .inner
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT name, peer_fingerprint, studio_addr FROM service_tokens
                     WHERE scope = 'sim_attach' AND revoked_at IS NULL
                       AND (expires_at IS NULL OR expires_at > ?1) AND studio_addr IS NOT NULL
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    [now_ms],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)
            })
            .await?;
        let Some((name, peer_fingerprint, addr)) = row else {
            return Ok(None);
        };
        let addr = addr.parse().map_err(|_| {
            StoreError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                format!("studio_addr {addr:?} is not an address").into(),
            ))
        })?;
        Ok(Some(PairedStudio {
            name,
            peer_fingerprint,
            addr,
        }))
    }

    /// Whether any `sim_attach` pairing is live, with an address or without.
    pub async fn studio_paired(&self) -> Result<bool, AuthError> {
        let now_ms = unix_ms(self.inner.clock.wall());
        Ok(self
            .inner
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM service_tokens
                     WHERE scope = 'sim_attach' AND revoked_at IS NULL
                       AND (expires_at IS NULL OR expires_at > ?1))",
                    [now_ms],
                    |row| row.get(0),
                )
                .map_err(StoreError::from)
            })
            .await?)
    }

    /// Admin routes, nested by the assembly under `/api/platform/v1`.
    pub fn service_token_routes(&self) -> Routes {
        Routes::new()
            .route(
                simi_http::handler!(list_tokens),
                RouteSpec {
                    auth: Auth::Session(Role::Admin),
                    audit: Audit::NotAudited("read only"),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .route(
                simi_http::handler!(revoke_token),
                RouteSpec {
                    auth: Auth::Session(Role::Admin),
                    audit: Audit::NotAudited(
                        "audited in the transaction that revokes the token, so a repeat \
                         that changes nothing leaves no row",
                    ),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .with_state(self.clone())
    }
}

/// Every token, newest first, revoked ones included.
#[utoipa::path(get, path = "/service-tokens", responses((status = 200, body = Vec<ServiceToken>)))]
async fn list_tokens(
    State(accounts): State<Accounts>,
) -> Result<Json<Vec<ServiceToken>>, AuthError> {
    Ok(Json(accounts.inner.store.read(all).await?))
}

/// Revokes a token. Its next request is refused. Revoking a revoked token
/// changes nothing and answers the same row.
#[utoipa::path(post, path = "/service-tokens/{id}/revoke", params(("id" = i64, Path)), responses((status = 200, body = ServiceToken)))]
async fn revoke_token(
    State(accounts): State<Accounts>,
    actor: Actor,
    Path(id): Path<i64>,
) -> Result<Json<ServiceToken>, AuthError> {
    let now_ms = unix_ms(accounts.inner.clock.wall());
    let token = accounts
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            let changed = tx.execute(
                "UPDATE service_tokens SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
                (id, now_ms),
            )?;
            let token = by_id(tx, id)?.ok_or(AuthError::ServiceTokenNotFound)?;
            if changed == 1 {
                simi_http::record_audit(
                    tx,
                    &actor,
                    REVOKE,
                    &format!("service_tokens/{id}"),
                    &serde_json::json!({ "name": token.name }),
                )?;
            }
            Ok::<_, AuthError>(token)
        })
        .await?;
    tracing::info!(id, "service token revoked");
    Ok(Json(token))
}

/// The same rules as a username: 1 to 64 characters after trimming, none
/// of them control characters.
fn parse_name(raw: &str) -> Result<String, AuthError> {
    let name = raw.trim();
    let length = name.chars().count();
    if length == 0 || length > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(AuthError::InvalidServiceTokenName);
    }
    Ok(name.to_owned())
}

fn token(row: &Row<'_>) -> rusqlite::Result<ServiceToken> {
    let scope: String = row.get(2)?;
    let scope = match scope.as_str() {
        "sim_attach" => TokenScope::SimAttach,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                format!("unknown scope {other:?}").into(),
            ));
        }
    };
    Ok(ServiceToken {
        id: row.get(0)?,
        name: row.get(1)?,
        scope,
        peer_fingerprint: row.get(3)?,
        created_by: row.get(4)?,
        created_at_ms: row.get(5)?,
        expires_at_ms: row.get(6)?,
        revoked_at_ms: row.get(7)?,
    })
}

fn by_hash(conn: &Connection, hash: &TokenHash) -> Result<Option<ServiceToken>, AuthError> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM service_tokens WHERE hash = ?1"),
            [&hash.0],
            token,
        )
        .optional()?)
}

fn by_id(conn: &Connection, id: i64) -> Result<Option<ServiceToken>, AuthError> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM service_tokens WHERE id = ?1"),
            [id],
            token,
        )
        .optional()?)
}

fn pinned_to(conn: &Connection, peer_fingerprint: &str) -> Result<Vec<ServiceToken>, AuthError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM service_tokens WHERE peer_fingerprint = ?1 ORDER BY id DESC"
    ))?;
    let rows = statement.query_map([peer_fingerprint], token)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn all(conn: &Connection) -> Result<Vec<ServiceToken>, AuthError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM service_tokens ORDER BY id DESC"
    ))?;
    let rows = statement.query_map([], token)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Whether `actor` is still an admin account, as the table says now.
fn is_admin(tx: &Transaction<'_>, actor: &Actor) -> Result<bool, AuthError> {
    let Actor::User { id, .. } = actor else {
        return Ok(false);
    };
    let role: Option<String> = tx
        .query_row("SELECT role FROM users WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(role.as_deref() == Some("admin"))
}

/// The id and name of each live token pinned to `peer_fingerprint`, now
/// revoked.
fn revoke_pinned(
    tx: &Transaction<'_>,
    peer_fingerprint: &str,
    now_ms: i64,
) -> Result<Vec<(i64, String)>, AuthError> {
    let mut statement = tx.prepare(
        "UPDATE service_tokens SET revoked_at = ?2
         WHERE peer_fingerprint = ?1 AND revoked_at IS NULL RETURNING id, name",
    )?;
    let rows = statement.query_map((peer_fingerprint, now_ms), |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn insert(
    tx: &Transaction<'_>,
    name: &str,
    hash: &TokenHash,
    new: &NewServiceToken,
    issuer: &Actor,
    now_ms: i64,
) -> Result<ServiceToken, AuthError> {
    let created_by = match issuer {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
    };
    tx.execute(
        "INSERT INTO service_tokens
         (name, hash, scope, peer_fingerprint, created_by, created_at, studio_addr)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        (
            name,
            &hash.0,
            new.scope.column(),
            &new.peer_fingerprint,
            &created_by,
            now_ms,
            new.studio_addr.map(|addr| addr.to_string()),
        ),
    )
    .map_err(|error| match StoreError::from(error) {
        StoreError::Constraint {
            kind: ConstraintKind::Unique,
            ..
        } => AuthError::ServiceTokenNameTaken,
        error => AuthError::from(error),
    })?;
    Ok(ServiceToken {
        id: tx.last_insert_rowid(),
        name: name.to_owned(),
        scope: new.scope,
        peer_fingerprint: new.peer_fingerprint.clone(),
        created_by,
        created_at_ms: now_ms,
        expires_at_ms: None,
        revoked_at_ms: None,
    })
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn with_authorization(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn only_one_bearer_simi_token_is_read() {
        assert!(matches!(bearer(&HeaderMap::new()), Ok(None)));
        let secret = TokenSecret::generate();
        let good = format!("Bearer {}", secret.expose());
        assert_eq!(
            bearer(&with_authorization(&[&good])).unwrap().unwrap().0,
            TokenHash::of(secret.expose()).0
        );
        for bad in [
            &[good.as_str(), good.as_str()][..],
            &["Basic dXNlcjpwYXNz"],
            &["Bearer "],
            &["Bearer 0123456789abcdef"],
        ] {
            assert_eq!(
                bearer(&with_authorization(bad)).err(),
                Some(AuthError::ServiceTokenInvalid),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_secret_never_prints() {
        let secret = TokenSecret::generate();
        assert_eq!(secret.expose().len(), PREFIX.len() + 2 * SECRET_BYTES);
        assert!(!format!("{secret:?}").contains(&secret.expose()[PREFIX.len()..]));
    }
}
