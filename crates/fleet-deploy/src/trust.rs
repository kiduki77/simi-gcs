//! The Ed25519 keys trusted to sign drone software (PLT-30), in `drone_release_keys`. An upload
//! needs its signer here, and so does a start of the release it signed. This store is separate
//! from the model signers: a model publisher must not be able to sign vehicle software.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use simi_http::{Actor, ApiError, AuditOutcome, DomainError, Params};
use simi_store::rusqlite::{Connection, ErrorCode, OptionalExtension};
use simi_store::{Durability, StoreError};
use simi_wire::release::TrustedKeys;
use utoipa::ToSchema;

use crate::kinds::software::SoftwareUpdates;
use crate::software_library::actor_name;
use crate::transfer::unix_ms;

/// The largest `public_key` text accepted (design §5).
const MAX_PUBLIC_KEY_BYTES: usize = 4096;
/// The longest key id: the drone's are `dxsky-release-` and 16 hex digits.
const MAX_KEY_ID_CHARS: usize = 128;
/// The DER prefix of an Ed25519 SubjectPublicKeyInfo, before the 32 key bytes.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
const PEM_BEGIN: &str = "-----BEGIN PUBLIC KEY-----";
const PEM_END: &str = "-----END PUBLIC KEY-----";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct TrustedKey {
    pub key_id: String,
    /// Lowercase hex sha256 of the 32 raw key bytes.
    pub fingerprint: String,
    pub added_by: String,
    pub added_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct TrustedKeyList {
    pub keys: Vec<TrustedKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
pub struct TrustedKeyAdd {
    pub key_id: String,
    /// A SubjectPublicKeyInfo PEM, or the 32 raw key bytes in base64.
    pub public_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrustError {
    InvalidKeyId,
    InvalidPublicKey,
    KeyExists,
    UnknownKey,
    Storage,
}

impl DomainError for TrustError {
    fn code(&self) -> &'static str {
        match self {
            Self::InvalidKeyId => "invalid_key_id",
            Self::InvalidPublicKey => "invalid_public_key",
            Self::KeyExists => "trusted_key_exists",
            Self::UnknownKey => "unknown_trusted_key",
            Self::Storage => "release_store_failed",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::InvalidKeyId | Self::InvalidPublicKey => StatusCode::UNPROCESSABLE_ENTITY,
            Self::KeyExists => StatusCode::CONFLICT,
            Self::UnknownKey => StatusCode::NOT_FOUND,
            Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        Params::new()
    }

    fn situations() -> &'static [&'static str] {
        &[
            "drone_release_key_settings_config_write_failed",
            "drone_release_key_settings_invalid_config",
            "drone_release_key_settings_invalid_public_key",
            "drone_release_key_settings_remove_key_unknown_trusted_key",
            "drone_release_key_settings_trusted_key_exists",
            "drone_release_key_settings_unknown_trusted_key",
        ]
    }
}

impl From<StoreError> for TrustError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "trusted release keys unreadable");
        TrustError::Storage
    }
}

fn valid_key_id(key_id: &str) -> bool {
    let mut chars = key_id.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && key_id.chars().count() <= MAX_KEY_ID_CHARS
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The 32 raw bytes of a PEM or base64 Ed25519 public key that is a valid curve point.
fn parse_public_key(text: &str) -> Option<[u8; 32]> {
    let text = text.trim();
    let raw: [u8; 32] = match text.strip_prefix(PEM_BEGIN) {
        Some(rest) => {
            let body: String = rest
                .strip_suffix(PEM_END)?
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            let der = STANDARD.decode(body).ok()?;
            der.strip_prefix(&ED25519_SPKI_PREFIX)?.try_into().ok()?
        }
        None => STANDARD.decode(text).ok()?.try_into().ok()?,
    };
    TrustedKeys::default()
        .insert(String::new(), &raw)
        .ok()
        .map(|()| raw)
}

fn fingerprint(raw: &[u8; 32]) -> String {
    hex::encode(Sha256::digest(raw))
}

/// The trusted keys as `verify_release` takes them, and each one's fingerprint.
pub(crate) struct Trusted {
    pub(crate) keys: TrustedKeys,
    pub(crate) fingerprints: BTreeMap<String, String>,
}

impl Trusted {
    /// Whether `key_id` is still trusted with the key whose fingerprint was recorded.
    pub(crate) fn still_trusts(&self, key_id: &str, fingerprint: &str) -> bool {
        self.fingerprints.get(key_id).map(String::as_str) == Some(fingerprint)
    }
}

pub(crate) fn trusted(conn: &Connection) -> Result<Trusted, StoreError> {
    let mut statement = conn.prepare("SELECT key_id, public_key FROM drone_release_keys")?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut trusted = Trusted {
        keys: TrustedKeys::default(),
        fingerprints: BTreeMap::new(),
    };
    for (key_id, public_key) in rows {
        let Some(raw) = parse_public_key(&public_key) else {
            tracing::error!(key_id, "a stored trusted release key does not read");
            continue;
        };
        if trusted.keys.insert(key_id.clone(), &raw).is_ok() {
            trusted.fingerprints.insert(key_id, fingerprint(&raw));
        }
    }
    Ok(trusted)
}

pub(crate) fn count(conn: &Connection) -> Result<u32, StoreError> {
    Ok(
        conn.query_row("SELECT count(*) FROM drone_release_keys", [], |row| {
            row.get(0)
        })?,
    )
}

fn outcome(key_id: &str, fingerprint: &str) -> Extension<AuditOutcome> {
    let mut params = serde_json::Map::new();
    params.insert("key_id".to_owned(), json!(key_id));
    params.insert("fingerprint".to_owned(), json!(fingerprint));
    Extension(AuditOutcome(params))
}

#[utoipa::path(get, path = "/software/trusted-keys",
    responses((status = 200, body = TrustedKeyList)))]
pub(crate) async fn list_trusted_keys(
    State(software): State<SoftwareUpdates>,
) -> Result<Json<TrustedKeyList>, ApiError> {
    let keys = software
        .parts
        .store
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT key_id, public_key, added_by, added_at FROM drone_release_keys
                 ORDER BY added_at, key_id",
            )?;
            let keys = statement
                .query_map([], |row| {
                    let public_key: String = row.get(1)?;
                    Ok(TrustedKey {
                        key_id: row.get(0)?,
                        fingerprint: parse_public_key(&public_key)
                            .map(|raw| fingerprint(&raw))
                            .unwrap_or_default(),
                        added_by: row.get(2)?,
                        added_at: row.get(3)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(keys)
        })
        .await
        .map_err(TrustError::from)?;
    Ok(Json(TrustedKeyList { keys }))
}

#[utoipa::path(post, path = "/software/trusted-keys", request_body = TrustedKeyAdd,
    responses((status = 201, body = TrustedKey)))]
pub(crate) async fn add_trusted_key(
    actor: Actor,
    State(software): State<SoftwareUpdates>,
    Json(body): Json<TrustedKeyAdd>,
) -> Result<(StatusCode, Extension<AuditOutcome>, Json<TrustedKey>), ApiError> {
    if !valid_key_id(&body.key_id) {
        return Err(TrustError::InvalidKeyId.into());
    }
    let raw = Some(&body.public_key)
        .filter(|text| text.len() <= MAX_PUBLIC_KEY_BYTES)
        .and_then(|text| parse_public_key(text))
        .ok_or(TrustError::InvalidPublicKey)?;
    let key = TrustedKey {
        key_id: body.key_id,
        fingerprint: fingerprint(&raw),
        added_by: actor_name(&actor),
        added_at: unix_ms(std::time::SystemTime::now()),
    };
    let (row, stored) = (key.clone(), STANDARD.encode(raw));
    software
        .parts
        .store
        .write(Durability::Normal, move |tx| {
            let inserted = tx.execute(
                "INSERT INTO drone_release_keys (key_id, public_key, fingerprint, added_by, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                (&row.key_id, &stored, &row.fingerprint, &row.added_by, row.added_at),
            );
            match inserted {
                Ok(_) => Ok(()),
                Err(error) if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                    Err(TrustError::KeyExists)
                }
                Err(error) => Err(TrustError::from(StoreError::from(error))),
            }
        })
        .await?;
    Ok((
        StatusCode::CREATED,
        outcome(&key.key_id, &key.fingerprint),
        Json(key),
    ))
}

#[utoipa::path(delete, path = "/software/trusted-keys/{key_id}",
    params(("key_id" = String, Path)), responses((status = 204)))]
pub(crate) async fn remove_trusted_key(
    State(software): State<SoftwareUpdates>,
    Path(key_id): Path<String>,
) -> Result<(StatusCode, Extension<AuditOutcome>), ApiError> {
    let id = key_id.clone();
    let removed = software
        .parts
        .store
        .write(Durability::Normal, move |tx| {
            let fingerprint: Option<String> = tx
                .query_row(
                    "DELETE FROM drone_release_keys WHERE key_id = ?1 RETURNING fingerprint",
                    [&id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok::<_, StoreError>(fingerprint)
        })
        .await
        .map_err(TrustError::from)?
        .ok_or(TrustError::UnknownKey)?;
    Ok((StatusCode::NO_CONTENT, outcome(&key_id, &removed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_ids_are_short_words() {
        assert!(valid_key_id("dxsky-release-0123abcd"));
        for bad in ["", "-a", "a b", "a/b", &"a".repeat(129)] {
            assert!(!valid_key_id(bad), "{bad:?}");
        }
    }
}
