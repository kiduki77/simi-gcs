//! `/model-record-signers`: Studio certificate fingerprints whose signed validation records
//! count as evidence without a network pairing.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{Actor, AuditOutcome};
use simi_store::Durability;
use simi_store::rusqlite::{self, Connection, OptionalExtension, params};
use utoipa::ToSchema;

use crate::error::{MAX_RECORD_SIGNERS, ModelsError};
use crate::{FleetModels, actor_name, audit_outcome, now_ms};

const MAX_NAME_CHARS: usize = 64;

/// A certificate fingerprint: 64 lowercase hex characters. Built only by `parse`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecordSignerFingerprint(String);

impl RecordSignerFingerprint {
    /// Accepts 64 hex characters in any case, or 32 colon-separated pairs, with surrounding
    /// spaces.
    pub fn parse(text: &str) -> Option<RecordSignerFingerprint> {
        let text = text.trim_matches(' ');
        let hex: String = if text.contains(':') {
            let pairs: Vec<&str> = text.split(':').collect();
            if pairs.len() != 32 || pairs.iter().any(|pair| pair.len() != 2) {
                return None;
            }
            pairs.concat()
        } else {
            text.to_owned()
        };
        (hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| RecordSignerFingerprint(hex.to_ascii_lowercase()))
    }

    /// A path parameter: exactly 64 lowercase hex characters, no other spelling.
    fn parse_exact(text: &str) -> Option<RecordSignerFingerprint> {
        (text.len() == 64
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| RecordSignerFingerprint(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRecordSigner {
    pub fingerprint: String,
    pub name: String,
    pub added_by: String,
    pub added_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRecordSignerList {
    /// Newest first.
    pub signers: Vec<ModelRecordSigner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelRecordSignerRequest {
    pub name: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRecordSignerAdded {
    pub signer: ModelRecordSigner,
    pub created: bool,
}

/// How a signer stands for one request: paired over the network, listed by an admin, both or
/// neither. A record counts while either holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SignerStanding {
    pub paired: Option<String>,
    pub listed: Option<String>,
}

impl SignerStanding {
    pub fn trusted(&self) -> bool {
        self.paired.is_some() || self.listed.is_some()
    }
}

fn check_name(raw: &str) -> Result<String, ModelsError> {
    let name = raw.trim();
    let bidi = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let chars = name.chars().count();
    if chars == 0 || chars > MAX_NAME_CHARS || name.chars().any(|c| c.is_control() || bidi(c)) {
        return Err(ModelsError::InvalidRecordSigner { field: "name" });
    }
    Ok(name.to_owned())
}

fn signer_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelRecordSigner> {
    Ok(ModelRecordSigner {
        fingerprint: row.get(0)?,
        name: row.get(1)?,
        added_by: row.get(2)?,
        added_at_ms: row.get(3)?,
    })
}

fn read_signer(
    conn: &Connection,
    fingerprint: &str,
) -> rusqlite::Result<Option<ModelRecordSigner>> {
    conn.query_row(
        "SELECT fingerprint, name, added_by, added_at FROM model_record_signers \
         WHERE fingerprint = ?1",
        [fingerprint],
        signer_row,
    )
    .optional()
}

/// The listed name of each of `fingerprints` that the list holds.
pub(crate) fn listed_names<'a>(
    conn: &Connection,
    fingerprints: impl IntoIterator<Item = &'a String>,
) -> rusqlite::Result<HashMap<String, String>> {
    let mut statement =
        conn.prepare_cached("SELECT name FROM model_record_signers WHERE fingerprint = ?1")?;
    let mut names = HashMap::new();
    for fingerprint in fingerprints {
        if let Some(name) = statement
            .query_row([fingerprint], |row| row.get::<_, String>(0))
            .optional()?
        {
            names.insert(fingerprint.clone(), name);
        }
    }
    Ok(names)
}

#[utoipa::path(get, path = "/model-record-signers",
    responses((status = 200, body = ModelRecordSignerList)))]
pub(crate) async fn list_record_signers(
    State(models): State<FleetModels>,
) -> Result<Json<ModelRecordSignerList>, ModelsError> {
    let signers = models
        .inner
        .store
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT fingerprint, name, added_by, added_at FROM model_record_signers \
                 ORDER BY added_at DESC, rowid DESC",
            )?;
            let signers = statement
                .query_map([], signer_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, ModelsError>(signers)
        })
        .await?;
    Ok(Json(ModelRecordSignerList { signers }))
}

#[utoipa::path(post, path = "/model-record-signers", request_body = ModelRecordSignerRequest,
    responses((status = 201, body = ModelRecordSignerAdded), (status = 200, body = ModelRecordSignerAdded),
        (status = 409, description = "`record_signer_exists` or `too_many_record_signers`"),
        (status = 422, description = "`invalid_record_signer`")))]
pub(crate) async fn add_record_signer(
    actor: Actor,
    State(models): State<FleetModels>,
    Json(request): Json<ModelRecordSignerRequest>,
) -> Result<
    (
        StatusCode,
        Extension<AuditOutcome>,
        Json<ModelRecordSignerAdded>,
    ),
    ModelsError,
> {
    let fingerprint = RecordSignerFingerprint::parse(&request.fingerprint).ok_or(
        ModelsError::InvalidRecordSigner {
            field: "fingerprint",
        },
    )?;
    let name = check_name(&request.name)?;
    let added_by = actor_name(&actor);
    let added_at = now_ms();
    let added = models
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            if let Some(existing) = read_signer(tx, fingerprint.as_str())? {
                if existing.name != name {
                    return Err(ModelsError::RecordSignerExists {
                        name: existing.name,
                    });
                }
                return Ok(ModelRecordSignerAdded {
                    signer: existing,
                    created: false,
                });
            }
            let listed: i64 =
                tx.query_row("SELECT count(*) FROM model_record_signers", [], |row| {
                    row.get(0)
                })?;
            if listed >= MAX_RECORD_SIGNERS {
                return Err(ModelsError::TooManyRecordSigners);
            }
            tx.execute(
                "INSERT INTO model_record_signers (fingerprint, name, added_by, added_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![fingerprint.as_str(), name, added_by, added_at],
            )?;
            let signer = read_signer(tx, fingerprint.as_str())?.ok_or(ModelsError::Storage)?;
            Ok(ModelRecordSignerAdded {
                signer,
                created: true,
            })
        })
        .await?;
    let status = if added.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let outcome = audit_outcome(json!({
        "fingerprint": added.signer.fingerprint,
        "name": added.signer.name,
        "created": added.created,
    }));
    Ok((status, outcome, Json(added)))
}

#[utoipa::path(delete, path = "/model-record-signers/{fingerprint}",
    params(("fingerprint" = String, Path)),
    responses((status = 200, body = ModelRecordSigner),
        (status = 404, description = "`unknown_record_signer`")))]
pub(crate) async fn remove_record_signer(
    State(models): State<FleetModels>,
    Path(fingerprint): Path<String>,
) -> Result<(Extension<AuditOutcome>, Json<ModelRecordSigner>), ModelsError> {
    let fingerprint = RecordSignerFingerprint::parse_exact(&fingerprint)
        .ok_or(ModelsError::UnknownRecordSigner)?;
    let removed = models
        .inner
        .store
        .write(Durability::Critical, move |tx| {
            let signer =
                read_signer(tx, fingerprint.as_str())?.ok_or(ModelsError::UnknownRecordSigner)?;
            tx.execute(
                "DELETE FROM model_record_signers WHERE fingerprint = ?1",
                [fingerprint.as_str()],
            )?;
            Ok::<_, ModelsError>(signer)
        })
        .await?;
    let outcome = audit_outcome(json!({
        "fingerprint": removed.fingerprint,
        "name": removed.name,
    }));
    Ok((outcome, Json(removed)))
}

#[cfg(test)]
mod tests;
