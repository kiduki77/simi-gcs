//! Two-phase audit. A row is written as `result_unknown` before the handler
//! runs and set to `accepted` or `rejected` after. `result_unknown` means
//! unknown, not pending. A row stays there when the process stopped, the
//! client went away, the handler panicked, or the second phase failed while
//! the handler ran, so nobody knows whether the change took effect.

use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;
use simi_store::rusqlite::{self, Transaction};
use simi_store::{Durability, MigrationSet, Store, StoreError};

use crate::auth::Actor;
use crate::error::{ApiError, HttpError};
use crate::route::EventKind;

/// The `audit_events` table. Apply it with the other domains' sets.
pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("audit", ["0001_audit_events", "0002_audit_event_ids"]);

pub(crate) struct AuditRow {
    pub(crate) actor: String,
    pub(crate) kind: &'static str,
    pub(crate) target: String,
    pub(crate) params_json: String,
}

/// What the handler learned only by running, such as how a flight command was confirmed. Put
/// it in the response's extensions; the second phase stores it under `outcome` in the row's
/// params.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditOutcome(pub serde_json::Map<String, serde_json::Value>);

/// The first phase as the gate queued it, resolving to the row id.
pub(crate) type Opened = Pin<Box<dyn Future<Output = Result<i64, StoreError>> + Send>>;

/// The second phase of a flight command's row, for a handler that finishes the command on a task
/// of its own. A handler that takes it owns the row: the gate no longer closes it, so the row
/// gets the command's real end even after the client went away. Dropped without closing, as when
/// the task panicked, the row stays `result_unknown`.
pub struct AuditCloser {
    store: Store,
    kind: &'static str,
    pub(crate) opened: Opened,
}

impl AuditCloser {
    pub(crate) fn new(store: Store, kind: &'static str, opened: Opened) -> Self {
        Self {
            store,
            kind,
            opened,
        }
    }

    /// Sets the row's result from `status` and stores `outcome`, as the gate does for a handler
    /// that answers.
    pub fn close(self, status: StatusCode, outcome: Option<AuditOutcome>) {
        let Self {
            store,
            kind,
            opened,
        } = self;
        tokio::spawn(async move {
            match opened.await {
                Ok(id) => close(&store, id, AuditResult::of(status), outcome),
                Err(error) => {
                    tracing::error!(kind, %error, "audit row not written, command ran");
                }
            }
        });
    }
}

/// Where the gate leaves the closer for the handler. Empty once the handler took it.
#[derive(Clone)]
pub(crate) struct Handover(Arc<Mutex<Option<AuditCloser>>>);

impl Handover {
    pub(crate) fn new(closer: AuditCloser) -> Self {
        Self(Arc::new(Mutex::new(Some(closer))))
    }

    /// The closer, unless the handler took it.
    pub(crate) fn take(&self) -> Option<AuditCloser> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for AuditCloser {
    type Rejection = ApiError;

    /// Only an audited route has a row to hand over, and only once.
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Handover>()
            .and_then(Handover::take)
            .ok_or_else(|| HttpError::Status(StatusCode::INTERNAL_SERVER_ERROR).into())
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AuditResult {
    Accepted,
    Rejected,
}

impl AuditResult {
    pub(crate) fn of(status: StatusCode) -> AuditResult {
        if status.is_client_error() || status.is_server_error() {
            AuditResult::Rejected
        } else {
            AuditResult::Accepted
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            AuditResult::Accepted => "accepted",
            AuditResult::Rejected => "rejected",
        }
    }
}

/// Writes one `accepted` row in the caller's transaction, so it commits or
/// rolls back with the change. For a change on an `Auth::Public` route that
/// learns who the caller is only inside the handler, such as a login: the
/// gate has no actor to audit before the handler runs.
pub fn record_audit(
    tx: &Transaction<'_>,
    actor: &Actor,
    kind: EventKind,
    target: &str,
    params: &serde_json::Value,
) -> rusqlite::Result<()> {
    insert_accepted(tx, &Actor::audit_name(Some(actor)), kind, target, params)
}

/// The `actor` of a row written at the server's own console, where access
/// to the machine is the credential.
pub const LOCAL_ACTOR: &str = "local";

/// [`record_audit`] for a change made at the console, such as the account
/// CLI resetting a password, with [`LOCAL_ACTOR`] as the actor.
pub fn record_local_audit(
    tx: &Transaction<'_>,
    kind: EventKind,
    target: &str,
    params: &serde_json::Value,
) -> rusqlite::Result<()> {
    insert_accepted(tx, LOCAL_ACTOR, kind, target, params)
}

/// [`record_audit`] for a change the server makes on its own, such as the retention job, with
/// `system:<name>` as the actor.
pub fn record_system_audit(
    tx: &Transaction<'_>,
    name: &str,
    kind: EventKind,
    target: &str,
    params: &serde_json::Value,
) -> rusqlite::Result<()> {
    insert_accepted(tx, &format!("system:{name}"), kind, target, params)
}

/// Deletes up to `limit` audit rows stamped before `cutoff` (the `at` column's ISO text) whose
/// id is at most `max_id`, oldest id first. Returns how many went. Only the retention job calls
/// it, and it audits the deletion in the same transaction.
pub fn prune_audit_before(
    tx: &Transaction<'_>,
    cutoff: &str,
    max_id: i64,
    limit: usize,
) -> rusqlite::Result<usize> {
    tx.execute(
        "DELETE FROM audit_events WHERE id IN (
             SELECT id FROM audit_events WHERE at < ?1 AND id <= ?2 ORDER BY id LIMIT ?3)",
        (cutoff, max_id, i64::try_from(limit).unwrap_or(i64::MAX)),
    )
}

fn insert_accepted(
    tx: &Transaction<'_>,
    actor: &str,
    kind: EventKind,
    target: &str,
    params: &serde_json::Value,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO audit_events (actor, kind, target, params_json, result)
         VALUES (?1, ?2, ?3, ?4, 'accepted')",
        (actor, kind.name(), target, params.to_string()),
    )?;
    Ok(())
}

/// Queues the first phase at once and resolves to the row id.
pub(crate) fn open(
    store: &Store,
    row: AuditRow,
    durability: Durability,
) -> impl Future<Output = Result<i64, StoreError>> + Send + 'static {
    store.write(durability, move |tx| {
        tx.execute(
            "INSERT INTO audit_events (actor, kind, target, params_json, result)
             VALUES (?1, ?2, ?3, ?4, 'result_unknown')",
            (&row.actor, row.kind, &row.target, &row.params_json),
        )?;
        Ok(tx.last_insert_rowid())
    })
}

/// Queues the second phase without making the response wait for it. If it
/// fails the row stays `result_unknown`, which is still true, and the
/// failure is logged.
pub(crate) fn close(store: &Store, id: i64, result: AuditResult, outcome: Option<AuditOutcome>) {
    let outcome =
        outcome.map(|AuditOutcome(outcome)| serde_json::Value::Object(outcome).to_string());
    let closed = store.write(Durability::Normal, move |tx| {
        tx.execute(
            "UPDATE audit_events
             SET result = ?2,
                 params_json = CASE WHEN ?3 IS NULL THEN params_json
                     ELSE json_set(params_json, '$.outcome', json(?3)) END
             WHERE id = ?1",
            (id, result.as_str(), outcome),
        )?;
        Ok::<_, StoreError>(())
    });
    tokio::spawn(async move {
        if let Err(error) = closed.await {
            tracing::error!(id, %error, "audit result not written, row stays result_unknown");
        }
    });
}

#[cfg(test)]
mod id_tests {
    use simi_store::{Durability, Store, StoreError};

    /// #137: retention may delete the newest row; the next row still takes a new id, so a backup
    /// watermark or an exported cursor never names two rows.
    #[tokio::test]
    async fn a_pruned_newest_audit_id_is_never_given_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[crate::MIGRATIONS]).await.unwrap();
        let (pruned, next) = store
            .write(Durability::Normal, |tx| {
                for _ in 0..3 {
                    tx.execute(
                        "INSERT INTO audit_events (at, actor, kind, target, params_json, result)
                         VALUES ('2020-01-01T00:00:00.000Z', 'a', 'k', 't', '{}', 'accepted')",
                        [],
                    )?;
                }
                let pruned = super::prune_audit_before(tx, "2030-01-01T00:00:00.000Z", 3, 10)?;
                tx.execute(
                    "INSERT INTO audit_events (actor, kind, target, params_json, result)
                     VALUES ('a', 'k', 't', '{}', 'accepted')",
                    [],
                )?;
                Ok::<_, StoreError>((pruned, tx.last_insert_rowid()))
            })
            .await
            .unwrap();
        assert_eq!(pruned, 3, "every old row goes, the newest too");
        assert_eq!(next, 4);
    }
}
