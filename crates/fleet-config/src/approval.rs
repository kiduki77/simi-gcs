//! Config push approval (spec FLT-22). An operator's push needs an admin's approval of exactly
//! the document, device, and secret versions the push would deliver. The approval binds to a
//! token over those; when any of them changes the token changes and the approval no longer
//! counts. Approvals are audited with the digest they approve.

use serde::Serialize;
use serde_json::json;
use simi_http::{Actor, EventKind, Role, record_audit};
use simi_store::rusqlite::{OptionalExtension, params};
use simi_store::{Durability, Store};
use simi_wire::ContentHash;
use simi_wire::config_digest::ConfigDigest;
use utoipa::ToSchema;

use crate::error::ConfigPushError;
use crate::push::Companion;

const APPROVE: EventKind = EventKind::setting("fleet.config.approve");

/// What one push would deliver, as far as an approval cares.
pub(crate) struct Binding<'a> {
    pub sysid: u8,
    pub companion: &'a Companion,
    pub digest: ConfigDigest,
    /// `(reference, version)` of each secret the document names, by reference.
    pub secrets: &'a [(String, u32)],
    /// The changed paths that decide how the vehicle reaches the GCS. A push of them must
    /// confirm the link change.
    pub link_paths: &'a [String],
}

/// The token an approval binds to: sha256 of the canonical JSON of the binding.
pub(crate) fn token(binding: &Binding<'_>) -> String {
    let secrets: Vec<_> = binding
        .secrets
        .iter()
        .map(|(reference, version)| json!([reference, version]))
        .collect();
    ContentHash::of(&json!({
        "scheme": "simi-config-approval/1",
        "sysid": binding.sysid,
        "device_id": binding.companion.device_id,
        "device_keys": binding.companion.keys,
        "digest": binding.digest.to_string(),
        "secrets": secrets,
        "link_paths": binding.link_paths,
    }))
    .expect("the binding is plain JSON")
    .to_string()
}

/// The approval the caller sees beside a preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ApprovalView {
    /// The caller's push needs an admin's approval. Admins push without one.
    pub required: bool,
    /// An admin approved the document this preview shows.
    pub approved: bool,
    pub approved_by: Option<String>,
    /// Unix milliseconds.
    pub approved_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct Approval {
    pub token: String,
    pub by: String,
    pub at: i64,
}

impl ApprovalView {
    pub(crate) fn new(actor: &Actor, current: Option<&str>, saved: Option<&Approval>) -> Self {
        let matching = saved.filter(|saved| current == Some(saved.token.as_str()));
        ApprovalView {
            required: !is_admin(actor),
            approved: matching.is_some(),
            approved_by: matching.map(|saved| saved.by.clone()),
            approved_at: matching.map(|saved| saved.at),
        }
    }
}

pub(crate) fn is_admin(actor: &Actor) -> bool {
    matches!(
        actor,
        Actor::User {
            role: Role::Admin,
            ..
        }
    )
}

pub(crate) fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => username.clone(),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

pub(crate) async fn load(store: &Store, sysid: u8) -> Result<Option<Approval>, ConfigPushError> {
    store
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT token, approved_by, approved_at FROM config_approvals WHERE sysid = ?1",
                    [sysid],
                    |row| {
                        Ok(Approval {
                            token: row.get(0)?,
                            by: row.get(1)?,
                            at: row.get(2)?,
                        })
                    },
                )
                .optional()?)
        })
        .await
}

/// Saves `token` as approved by `actor` and audits it with the digest, in one transaction.
pub(crate) async fn save(
    store: &Store,
    actor: &Actor,
    sysid: u8,
    token: String,
    digest: ConfigDigest,
    at: i64,
) -> Result<Approval, ConfigPushError> {
    let approval = Approval {
        token,
        by: actor_name(actor),
        at,
    };
    let saved = approval.clone();
    let actor = actor.clone();
    store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                "INSERT INTO config_approvals (sysid, token, digest, approved_by, approved_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (sysid) DO UPDATE SET \
                 token = excluded.token, digest = excluded.digest, \
                 approved_by = excluded.approved_by, approved_at = excluded.approved_at",
                params![sysid, saved.token, digest.to_string(), saved.by, saved.at],
            )?;
            record_audit(
                tx,
                &actor,
                APPROVE,
                &format!("/api/fleet/v1/vehicles/{sysid}/config/approve"),
                &json!({ "sysid": sysid, "digest": digest.to_string() }),
            )?;
            Ok::<_, ConfigPushError>(())
        })
        .await?;
    Ok(approval)
}
