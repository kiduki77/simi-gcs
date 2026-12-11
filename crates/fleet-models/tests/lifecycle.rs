mod support;

use std::sync::Arc;

use axum::http::StatusCode;
use fleet_models::{DeployableModel, GateError, Target, VehicleKind};
use serde_json::{Value, json};
use simi_store::StoreError;
use simi_store::rusqlite::OptionalExtension as _;
use simi_wire::ai::ApprovalState;
use support::{
    OPERATOR, Server, StudioKey, onnx_model, passing, pytorch_model, report_empty, seen, vehicle,
};

const UNKNOWN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn pending_live() -> Value {
    json!({ "approval": { "state": "pending" }, "archived": null })
}

/// `lifecycle` of `GET /models/{sha256}`, or `None` on 404 `unknown_model`.
async fn lifecycle(server: &Server, sha256: &str) -> Option<Value> {
    let (status, body) = server.get(&format!("/models/{sha256}"), OPERATOR).await;
    match status {
        StatusCode::OK => Some(body["lifecycle"].clone()),
        StatusCode::NOT_FOUND => {
            assert_eq!(
                body["code"], "unknown_model",
                "GET /models/{sha256}: {body}"
            );
            None
        }
        _ => panic!("GET /models/{sha256}: {status} {body}"),
    }
}

/// The models row as stored: `(approval, archived)`.
async fn models_row(server: &Server, sha256: &str) -> Option<(String, bool)> {
    let sha256 = sha256.to_owned();
    server
        .store
        .read(move |conn| {
            Ok::<_, StoreError>(
                conn.query_row(
                    "SELECT approval, archived_at IS NOT NULL FROM models WHERE sha256 = ?1",
                    [sha256],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
                )
                .optional()?,
            )
        })
        .await
        .unwrap()
}

/// The `model_revocations` row: `(revoked_at, reason)`.
async fn revocation(server: &Server, sha256: &str) -> Option<(i64, String)> {
    let sha256 = sha256.to_owned();
    server
        .store
        .read(move |conn| {
            Ok::<_, StoreError>(
                conn.query_row(
                    "SELECT revoked_at, reason FROM model_revocations WHERE sha256 = ?1",
                    [sha256],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?,
            )
        })
        .await
        .unwrap()
}

async fn evidence_digest(server: &Server, sha256: &str) -> Option<String> {
    let sha256 = sha256.to_owned();
    server
        .store
        .read(move |conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT evidence_digest FROM models WHERE sha256 = ?1",
                [sha256],
                |row| row.get::<_, Option<String>>(0),
            )?)
        })
        .await
        .unwrap()
}

async fn evidence_rows(server: &Server, sha256: &str) -> i64 {
    server
        .count(&format!(
            "SELECT count(*) FROM model_evidence WHERE model_sha256 = '{sha256}'"
        ))
        .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    PendingLive,
    ApprovedLive,
    RevokedLive,
    PendingArchived,
    ApprovedArchived,
    RevokedArchived,
    Absent,
    Tombstoned,
}

const STATES: [State; 8] = [
    State::PendingLive,
    State::ApprovedLive,
    State::RevokedLive,
    State::PendingArchived,
    State::ApprovedArchived,
    State::RevokedArchived,
    State::Absent,
    State::Tombstoned,
];

/// The evidence verdict `E` a pending model is set up with. Approved states always hold the
/// passing bench record their approval rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum E {
    None,
    Failing,
    Passing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    ImportRecord,
    ApproveStandard,
    ApproveException,
    Revoke,
    Archive,
    Delete,
    UploadSameBytes,
}

const ACTIONS: [Action; 7] = [
    Action::ImportRecord,
    Action::ApproveStandard,
    Action::ApproveException,
    Action::Revoke,
    Action::Archive,
    Action::Delete,
    Action::UploadSameBytes,
];

#[derive(Debug, Clone, Copy)]
enum Outcome {
    /// 200, and the model is now in this state.
    Moves(State),
    /// 201, and the model is now in this state.
    Creates(State),
    /// 200 with nothing changed: `changed: false`, or the existing model.
    Keeps,
    /// The error, with the state unchanged.
    Refuses(StatusCode, &'static str),
}

#[derive(Debug, Clone, Copy)]
struct Cell {
    state: State,
    e: E,
    action: Action,
    outcome: Outcome,
}

impl Cell {
    fn label(&self) -> String {
        format!("{:?} (E={:?}) / {:?}", self.state, self.e, self.action)
    }
}

/// Section 3, one entry per cell, and one per listed `E` value in the approve cells.
fn table() -> Vec<Cell> {
    use Action::*;
    use Outcome::*;
    use State::*;
    const CONFLICT: StatusCode = StatusCode::CONFLICT;
    const UNKNOWN_MODEL: Outcome = Refuses(StatusCode::NOT_FOUND, "unknown_model");
    let cell = |state, e, action, outcome| Cell {
        state,
        e,
        action,
        outcome,
    };
    vec![
        cell(PendingLive, E::None, ImportRecord, Creates(PendingLive)),
        cell(
            PendingLive,
            E::Passing,
            ApproveStandard,
            Moves(ApprovedLive),
        ),
        cell(
            PendingLive,
            E::Failing,
            ApproveStandard,
            Refuses(CONFLICT, "approval_evidence_failed"),
        ),
        cell(
            PendingLive,
            E::None,
            ApproveStandard,
            Refuses(CONFLICT, "validation_record_required"),
        ),
        cell(
            PendingLive,
            E::Failing,
            ApproveException,
            Moves(ApprovedLive),
        ),
        cell(
            PendingLive,
            E::Passing,
            ApproveException,
            Refuses(CONFLICT, "exception_not_needed"),
        ),
        cell(
            PendingLive,
            E::None,
            ApproveException,
            Refuses(CONFLICT, "validation_record_required"),
        ),
        cell(
            PendingLive,
            E::Passing,
            Revoke,
            Refuses(CONFLICT, "model_not_approved"),
        ),
        cell(PendingLive, E::None, Archive, Moves(PendingArchived)),
        cell(
            PendingLive,
            E::None,
            Delete,
            Refuses(CONFLICT, "model_not_archived"),
        ),
        cell(PendingLive, E::None, UploadSameBytes, Keeps),
        cell(
            ApprovedLive,
            E::Passing,
            ImportRecord,
            Creates(ApprovedLive),
        ),
        cell(
            ApprovedLive,
            E::Passing,
            ApproveStandard,
            Refuses(CONFLICT, "already_approved"),
        ),
        cell(
            ApprovedLive,
            E::Passing,
            ApproveException,
            Refuses(CONFLICT, "already_approved"),
        ),
        cell(ApprovedLive, E::Passing, Revoke, Moves(RevokedLive)),
        cell(ApprovedLive, E::Passing, Archive, Moves(ApprovedArchived)),
        cell(
            ApprovedLive,
            E::Passing,
            Delete,
            Refuses(CONFLICT, "model_not_archived"),
        ),
        cell(ApprovedLive, E::Passing, UploadSameBytes, Keeps),
        cell(
            RevokedLive,
            E::Passing,
            ImportRecord,
            Refuses(CONFLICT, "model_revoked"),
        ),
        cell(
            RevokedLive,
            E::Passing,
            ApproveStandard,
            Refuses(CONFLICT, "model_revoked"),
        ),
        cell(
            RevokedLive,
            E::Passing,
            ApproveException,
            Refuses(CONFLICT, "model_revoked"),
        ),
        cell(RevokedLive, E::Passing, Revoke, Keeps),
        cell(RevokedLive, E::Passing, Archive, Moves(RevokedArchived)),
        cell(
            RevokedLive,
            E::Passing,
            Delete,
            Refuses(CONFLICT, "model_not_archived"),
        ),
        cell(RevokedLive, E::Passing, UploadSameBytes, Keeps),
        cell(
            PendingArchived,
            E::None,
            ImportRecord,
            Refuses(CONFLICT, "model_archived"),
        ),
        cell(
            PendingArchived,
            E::Passing,
            ApproveStandard,
            Refuses(CONFLICT, "model_archived"),
        ),
        cell(
            PendingArchived,
            E::Failing,
            ApproveStandard,
            Refuses(CONFLICT, "model_archived"),
        ),
        cell(
            PendingArchived,
            E::None,
            ApproveStandard,
            Refuses(CONFLICT, "model_archived"),
        ),
        cell(
            PendingArchived,
            E::Failing,
            ApproveException,
            Refuses(CONFLICT, "model_archived"),
        ),
        cell(
            PendingArchived,
            E::Passing,
            ApproveException,
            Refuses(CONFLICT, "model_archived"),
        ),
        cell(
            PendingArchived,
            E::None,
            ApproveException,
            Refuses(CONFLICT, "model_archived"),
        ),
        cell(
            PendingArchived,
            E::Passing,
            Revoke,
            Refuses(CONFLICT, "model_not_approved"),
        ),
        cell(PendingArchived, E::None, Archive, Keeps),
        cell(PendingArchived, E::Passing, Delete, Moves(Absent)),
        cell(PendingArchived, E::None, UploadSameBytes, Keeps),
        cell(
            ApprovedArchived,
            E::Passing,
            ImportRecord,
            Refuses(CONFLICT, "model_archived"),
        ),
        cell(
            ApprovedArchived,
            E::Passing,
            ApproveStandard,
            Refuses(CONFLICT, "already_approved"),
        ),
        cell(
            ApprovedArchived,
            E::Passing,
            ApproveException,
            Refuses(CONFLICT, "already_approved"),
        ),
        cell(ApprovedArchived, E::Passing, Revoke, Moves(RevokedArchived)),
        cell(ApprovedArchived, E::Passing, Archive, Keeps),
        cell(ApprovedArchived, E::Passing, Delete, Moves(Absent)),
        cell(ApprovedArchived, E::Passing, UploadSameBytes, Keeps),
        cell(
            RevokedArchived,
            E::Passing,
            ImportRecord,
            Refuses(CONFLICT, "model_revoked"),
        ),
        cell(
            RevokedArchived,
            E::Passing,
            ApproveStandard,
            Refuses(CONFLICT, "model_revoked"),
        ),
        cell(
            RevokedArchived,
            E::Passing,
            ApproveException,
            Refuses(CONFLICT, "model_revoked"),
        ),
        cell(RevokedArchived, E::Passing, Revoke, Keeps),
        cell(RevokedArchived, E::Passing, Archive, Keeps),
        cell(RevokedArchived, E::Passing, Delete, Moves(Tombstoned)),
        cell(RevokedArchived, E::Passing, UploadSameBytes, Keeps),
        cell(Absent, E::Passing, ImportRecord, UNKNOWN_MODEL),
        cell(Absent, E::Passing, ApproveStandard, UNKNOWN_MODEL),
        cell(Absent, E::Failing, ApproveException, UNKNOWN_MODEL),
        cell(Absent, E::Passing, Revoke, UNKNOWN_MODEL),
        cell(Absent, E::Passing, Archive, UNKNOWN_MODEL),
        cell(Absent, E::Passing, Delete, UNKNOWN_MODEL),
        cell(Absent, E::Passing, UploadSameBytes, Creates(PendingLive)),
        cell(Tombstoned, E::Passing, ImportRecord, UNKNOWN_MODEL),
        cell(Tombstoned, E::Passing, ApproveStandard, UNKNOWN_MODEL),
        cell(Tombstoned, E::Passing, ApproveException, UNKNOWN_MODEL),
        cell(Tombstoned, E::Passing, Revoke, UNKNOWN_MODEL),
        cell(Tombstoned, E::Passing, Archive, UNKNOWN_MODEL),
        cell(Tombstoned, E::Passing, Delete, UNKNOWN_MODEL),
        cell(
            Tombstoned,
            E::Passing,
            UploadSameBytes,
            Refuses(CONFLICT, "model_revoked"),
        ),
    ]
}

/// What a client and the store show for a sha256.
#[derive(Debug, PartialEq, Eq)]
struct Observed {
    /// `lifecycle.approval.state` and whether `lifecycle.archived` is set, from the API.
    api: Option<(String, bool)>,
    /// `models.approval` and whether `archived_at` is set.
    row: Option<(String, bool)>,
    tombstone: bool,
}

fn expected(state: State) -> Observed {
    use State::*;
    let (word, column, archived, tombstone) = match state {
        PendingLive => (Some("pending"), Some("pending"), false, false),
        ApprovedLive => (Some("approved"), Some("approved"), false, false),
        RevokedLive => (Some("revoked"), Some("approved"), false, true),
        PendingArchived => (Some("pending"), Some("pending"), true, false),
        ApprovedArchived => (Some("approved"), Some("approved"), true, false),
        RevokedArchived => (Some("revoked"), Some("approved"), true, true),
        Absent => (None, None, false, false),
        Tombstoned => (None, None, false, true),
    };
    Observed {
        api: word.map(|word| (word.to_owned(), archived)),
        row: column.map(|column| (column.to_owned(), archived)),
        tombstone,
    }
}

async fn observe(server: &Server, sha256: &str) -> Observed {
    let api = lifecycle(server, sha256).await.map(|lifecycle| {
        (
            lifecycle["approval"]["state"]
                .as_str()
                .unwrap_or("<missing>")
                .to_owned(),
            !lifecycle["archived"].is_null(),
        )
    });
    Observed {
        api,
        row: models_row(server, sha256).await,
        tombstone: revocation(server, sha256).await.is_some(),
    }
}

fn expect_status(answer: &(StatusCode, Value), status: StatusCode, step: &str) {
    assert_eq!(answer.0, status, "{step}: {}", answer.1);
}

async fn add_evidence(server: &Server, sha256: &str, e: E, at: &str) {
    let passed = match e {
        E::None => return,
        E::Failing => false,
        E::Passing => true,
    };
    let answer = server.bench(sha256, passed, "bench run").await;
    expect_status(
        &answer,
        StatusCode::CREATED,
        &format!("{at}: setup bench record"),
    );
}

/// Uploads `onnx_model(n)` and walks it into `state` through the routes.
async fn reach(server: &Server, state: State, e: E, n: u32, at: &str) -> String {
    use State::*;
    let approved = matches!(
        state,
        ApprovedLive | RevokedLive | ApprovedArchived | RevokedArchived | Tombstoned
    );
    let sha256 = if approved {
        server.approved(n).await.0
    } else {
        let (sha256, _) = server.onnx(n).await;
        add_evidence(server, &sha256, e, at).await;
        sha256
    };
    if matches!(state, RevokedLive | RevokedArchived | Tombstoned) {
        let answer = server.revoke(&sha256, "revoked in setup").await;
        expect_status(&answer, StatusCode::OK, &format!("{at}: setup revoke"));
    }
    if matches!(
        state,
        PendingArchived | ApprovedArchived | RevokedArchived | Absent | Tombstoned
    ) {
        let answer = server.archive(&sha256).await;
        expect_status(&answer, StatusCode::OK, &format!("{at}: setup archive"));
    }
    if matches!(state, Absent | Tombstoned) {
        let answer = server.delete_model(&sha256).await;
        expect_status(&answer, StatusCode::OK, &format!("{at}: setup delete"));
    }
    assert_eq!(
        observe(server, &sha256).await,
        expected(state),
        "{at}: setup reached the state"
    );
    sha256
}

async fn act(server: &Server, sha256: &str, n: u32, action: Action) -> (StatusCode, Value) {
    let token = || async {
        if models_row(server, sha256).await.is_some() {
            server.token(sha256).await
        } else {
            "0".repeat(64)
        }
    };
    match action {
        Action::ImportRecord => server.bench(sha256, true, "another bench run").await,
        Action::ApproveStandard => {
            server
                .approve(sha256, &token().await, "approved by the table test")
                .await
        }
        Action::ApproveException => {
            server
                .approve_exception(
                    sha256,
                    &token().await,
                    "failed evidence accepted by the table test",
                    true,
                )
                .await
        }
        Action::Revoke => server.revoke(sha256, "revoked by the table test").await,
        Action::Archive => server.archive(sha256).await,
        Action::Delete => server.delete_model(sha256).await,
        Action::UploadSameBytes => {
            server
                .upload_raw(&format!("det-{n}.onnx"), &onnx_model(n))
                .await
        }
    }
}

fn assert_success_body(cell: &Cell, sha256: &str, before: Option<&Value>, body: &Value) {
    let at = cell.label();
    match (cell.action, cell.outcome) {
        (Action::ImportRecord, _) => {
            assert_eq!(
                body["source"], "person_entered",
                "{at}: evidence body {body}"
            );
        }
        (Action::ApproveStandard | Action::ApproveException, _) => {
            let basis = if cell.action == Action::ApproveStandard {
                "standard"
            } else {
                "exception"
            };
            let approval = &body["model"]["lifecycle"]["approval"];
            assert_eq!(approval["state"], "approved", "{at}: view {body}");
            assert_eq!(approval["approval"]["basis"], basis, "{at}: view {body}");
            assert_eq!(body["stage"], "approved", "{at}: view {body}");
        }
        (Action::Revoke, outcome) => {
            let changed = matches!(outcome, Outcome::Moves(_));
            assert_eq!(body["changed"], changed, "{at}: revoke result {body}");
            assert_eq!(
                body["approval"]["model"]["lifecycle"]["approval"]["state"], "revoked",
                "{at}: revoke result {body}"
            );
        }
        (Action::Archive, outcome) => {
            let changed = matches!(outcome, Outcome::Moves(_));
            assert_eq!(body["changed"], changed, "{at}: archive result {body}");
            assert!(
                body["model"]["lifecycle"]["archived"].is_object(),
                "{at}: archive result {body}"
            );
        }
        (Action::Delete, _) => {
            assert_eq!(body["sha256"], sha256, "{at}: delete result {body}");
            assert_eq!(body["files_deferred"], false, "{at}: delete result {body}");
        }
        (Action::UploadSameBytes, Outcome::Creates(_)) => {
            assert_eq!(body["sha256"], sha256, "{at}: upload result {body}");
            assert_eq!(
                body["lifecycle"],
                pending_live(),
                "{at}: upload result {body}"
            );
        }
        (Action::UploadSameBytes, _) => {
            assert_eq!(body["sha256"], sha256, "{at}: upload result {body}");
            assert_eq!(
                Some(&body["lifecycle"]),
                before,
                "{at}: upload answers the existing model {body}"
            );
        }
    }
}

async fn run_cell(server: Arc<Server>, n: u32, cell: Cell) {
    let at = cell.label();
    let sha256 = reach(&server, cell.state, cell.e, n, &at).await;
    let lifecycle_before = lifecycle(&server, &sha256).await;
    let evidence_before = evidence_rows(&server, &sha256).await;
    let revocation_before = revocation(&server, &sha256).await;

    let (status, body) = act(&server, &sha256, n, cell.action).await;

    let after = match cell.outcome {
        Outcome::Moves(after) => {
            assert_eq!(status, StatusCode::OK, "{at}: {body}");
            after
        }
        Outcome::Creates(after) => {
            assert_eq!(status, StatusCode::CREATED, "{at}: {body}");
            after
        }
        Outcome::Keeps => {
            assert_eq!(status, StatusCode::OK, "{at}: {body}");
            cell.state
        }
        Outcome::Refuses(refusal, code) => {
            assert_eq!(status, refusal, "{at}: {body}");
            assert_eq!(body["code"], code, "{at}: {body}");
            if code == "model_revoked" {
                let (revoked_at, _) = revocation_before.clone().expect("a revoked state");
                assert_eq!(
                    body["params"]["revoked_at_ms"], revoked_at,
                    "{at}: model_revoked names the revocation time"
                );
            }
            cell.state
        }
    };
    if !matches!(cell.outcome, Outcome::Refuses(..)) {
        assert_success_body(&cell, &sha256, lifecycle_before.as_ref(), &body);
    }
    assert_eq!(
        observe(&server, &sha256).await,
        expected(after),
        "{at}: state afterwards"
    );

    let evidence_after = evidence_rows(&server, &sha256).await;
    let evidence_expected = match (cell.action, cell.outcome, after) {
        (Action::ImportRecord, Outcome::Creates(_), _) => evidence_before + 1,
        (_, _, State::Absent | State::Tombstoned) => 0,
        _ => evidence_before,
    };
    assert_eq!(
        evidence_after, evidence_expected,
        "{at}: evidence rows afterwards"
    );
    if revocation_before.is_some() {
        assert_eq!(
            revocation(&server, &sha256).await,
            revocation_before,
            "{at}: the first revocation stays"
        );
    }
}

fn panic_text(error: tokio::task::JoinError) -> String {
    match error.try_into_panic() {
        Ok(payload) => payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
            })
            .unwrap_or_else(|| "a panic without a message".to_owned()),
        Err(error) => error.to_string(),
    }
}

#[tokio::test]
async fn transition_table_is_exhaustive() {
    let table = table();
    for state in STATES {
        for action in ACTIONS {
            assert!(
                table
                    .iter()
                    .any(|cell| cell.state == state && cell.action == action),
                "the table has no cell for {state:?} / {action:?}"
            );
        }
    }

    let server = Arc::new(support::server().await);
    let total = table.len();
    let mut failures = Vec::new();
    for (n, cell) in (1..).zip(table) {
        if let Err(error) = tokio::spawn(run_cell(Arc::clone(&server), n, cell)).await {
            failures.push(format!("{}: {}", cell.label(), panic_text(error)));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {total} cells failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn a_new_model_is_pending_and_live() {
    let server = support::server().await;
    let (sha256, _) = server.onnx(1).await;

    let (status, list) = server.get("/models", OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let listed = list["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["sha256"] == sha256.as_str())
        .unwrap_or_else(|| panic!("the list holds the upload: {list}"));
    assert_eq!(listed["lifecycle"], pending_live(), "GET /models");

    assert_eq!(
        lifecycle(&server, &sha256).await,
        Some(pending_live()),
        "GET /models/{{sha256}}"
    );
}

fn assert_forbidden(answer: &(StatusCode, Value), route: &str) {
    assert_eq!(
        answer.0,
        StatusCode::FORBIDDEN,
        "operator on {route}: {}",
        answer.1
    );
    assert_eq!(
        answer.1["code"], "forbidden",
        "operator on {route}: {}",
        answer.1
    );
}

#[tokio::test]
async fn operators_read_approval_but_do_not_change_it() {
    let server = support::server().await;
    let (pending, _) = server.onnx(1).await;
    let (status, evidence) = server.bench(&pending, true, "bench pass").await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "admin bench record: {evidence}"
    );
    let evidence_id = evidence["id"].as_i64().expect("evidence id");
    let (approved, _) = server.approved(2).await;
    let (archived, _) = server.onnx(3).await;
    let (status, body) = server.archive(&archived).await;
    assert_eq!(status, StatusCode::OK, "admin archive: {body}");
    server.facts.set(vec![vehicle(1, seen(report_empty(), 5))]);

    for path in [
        format!("/models/{pending}/approval"),
        format!("/models/{pending}/evidence/{evidence_id}"),
        format!("/models/{pending}/compatibility"),
    ] {
        let (status, body) = server.get(&path, OPERATOR).await;
        assert_eq!(status, StatusCode::OK, "operator GET {path}: {body}");
    }
    let (status, body) = server
        .post(
            &format!("/models/{pending}/compatibility/refresh"),
            OPERATOR,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "operator refresh: {body}");

    let token = server.token(&pending).await;
    assert_forbidden(
        &server
            .post_bytes(
                &format!("/models/{pending}/validation-records"),
                OPERATOR,
                b"{}".to_vec(),
            )
            .await,
        "validation-records",
    );
    assert_forbidden(
        &server
            .post_json(
                &format!("/models/{pending}/bench-records"),
                OPERATOR,
                &json!({ "kind": "bench", "passed": true, "summary": "operator", "metrics": [] }),
            )
            .await,
        "bench-records",
    );
    assert_forbidden(
        &server
            .post_json(
                &format!("/models/{pending}/approve"),
                OPERATOR,
                &json!({ "basis": "standard", "approval_token": token, "reason": "operator" }),
            )
            .await,
        "approve",
    );
    assert_forbidden(
        &server
            .post_json(
                &format!("/models/{approved}/revoke"),
                OPERATOR,
                &json!({ "reason": "operator" }),
            )
            .await,
        "revoke",
    );
    assert_forbidden(
        &server
            .post(&format!("/models/{pending}/archive"), OPERATOR)
            .await,
        "archive",
    );
    assert_forbidden(
        &server
            .delete(&format!("/models/{archived}"), OPERATOR)
            .await,
        "delete",
    );

    assert_eq!(
        lifecycle(&server, &pending).await,
        Some(pending_live()),
        "the pending model is unchanged"
    );
    assert_eq!(
        evidence_rows(&server, &pending).await,
        1,
        "no evidence added"
    );
    assert_eq!(
        lifecycle(&server, &approved).await.unwrap()["approval"]["state"],
        "approved",
        "the approved model is not revoked"
    );
    assert_eq!(revocation(&server, &approved).await, None, "no tombstone");
    assert_eq!(
        models_row(&server, &archived).await,
        Some(("pending".to_owned(), true)),
        "the archived model is not deleted"
    );
}

#[tokio::test]
async fn routes_answer_unknown_models_with_404() {
    let server = support::server().await;
    let u = UNKNOWN;
    let answers = [
        (
            "GET /models/{sha256}",
            server.get(&format!("/models/{u}"), OPERATOR).await,
        ),
        (
            "GET approval",
            server.get(&format!("/models/{u}/approval"), OPERATOR).await,
        ),
        (
            "GET evidence/{id}",
            server
                .get(&format!("/models/{u}/evidence/1"), OPERATOR)
                .await,
        ),
        (
            "GET compatibility",
            server
                .get(&format!("/models/{u}/compatibility"), OPERATOR)
                .await,
        ),
        (
            "POST compatibility/refresh",
            server
                .post(&format!("/models/{u}/compatibility/refresh"), OPERATOR)
                .await,
        ),
        (
            "POST bench-records",
            server.bench(u, true, "bench pass").await,
        ),
        (
            "POST approve standard",
            server.approve(u, &"0".repeat(64), "approve unknown").await,
        ),
        (
            "POST approve exception",
            server
                .approve_exception(u, &"0".repeat(64), "approve unknown model", true)
                .await,
        ),
        ("POST revoke", server.revoke(u, "revoke unknown").await),
        ("POST archive", server.archive(u).await),
        ("DELETE", server.delete_model(u).await),
    ];
    for (route, (status, body)) in answers {
        assert_eq!(status, StatusCode::NOT_FOUND, "{route}: {body}");
        assert_eq!(body["code"], "unknown_model", "{route}: {body}");
    }

    // A file that verifies, from a trusted signer, naming this sha256: 404 is then the only
    // right answer whatever order the import checks run in.
    let key = StudioKey::new();
    server.signers.trust(&key, "Studio A");
    let (status, body) = server.import(u, key.sign(&passing(u, 1024, 1))).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "POST validation-records: {body}"
    );
    assert_eq!(
        body["code"], "unknown_model",
        "POST validation-records: {body}"
    );

    for table in ["models", "model_evidence", "model_revocations"] {
        assert_eq!(
            server.count(&format!("SELECT count(*) FROM {table}")).await,
            0,
            "nothing stored in {table}"
        );
    }
}

#[tokio::test]
async fn approval_survives_restart() {
    let server = support::server().await;
    let (sha256, _) = server.onnx(1).await;
    let (status, body) = server.bench(&sha256, true, "rig 3: precision 0.91").await;
    assert_eq!(status, StatusCode::CREATED, "bench record: {body}");
    let token = server.token(&sha256).await;
    let (status, body) = server
        .approve(&sha256, &token, "bench passed on rig 3")
        .await;
    assert_eq!(status, StatusCode::OK, "approve: {body}");
    let (revoked, _) = server.approved(2).await;
    let (status, body) = server
        .revoke(&revoked, "false positives in the field")
        .await;
    assert_eq!(status, StatusCode::OK, "revoke: {body}");

    let approved_before = lifecycle(&server, &sha256).await.expect("approved model");
    let approval = &approved_before["approval"];
    assert_eq!(
        approval["state"], "approved",
        "before restart: {approved_before}"
    );
    assert_eq!(approval["approval"]["basis"], "standard", "before restart");
    assert_eq!(
        approval["approval"]["reason"], "bench passed on rig 3",
        "before restart"
    );
    assert_eq!(
        approval["approval"]["counted"],
        json!({ "studio": 0, "person": 1 }),
        "before restart"
    );
    let (status, view_before) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "view before restart: {view_before}");
    let digest_before = evidence_digest(&server, &sha256).await;
    assert!(
        digest_before
            .as_deref()
            .is_some_and(|digest| !digest.is_empty()),
        "approve stores an evidence digest: {digest_before:?}"
    );
    let revoked_before = lifecycle(&server, &revoked).await.expect("revoked model");
    let tombstone_before = revocation(&server, &revoked).await;
    assert!(tombstone_before.is_some(), "revoke writes the tombstone");

    let server = server.restart().await;

    assert_eq!(
        lifecycle(&server, &sha256).await,
        Some(approved_before),
        "state, basis, reason and counted kinds persist"
    );
    let (status, view_after) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "view after restart: {view_after}");
    assert_eq!(
        view_after["evidence"], view_before["evidence"],
        "the evidence persists"
    );
    assert_eq!(
        evidence_digest(&server, &sha256).await,
        digest_before,
        "the evidence digest is unchanged"
    );
    let audit = server.audit("fleet.models.approve").await;
    assert_eq!(audit.len(), 2, "one audit row per approval: {audit:?}");
    assert!(
        audit.iter().all(|(result, _)| result == "accepted"),
        "approve audit rows are accepted: {audit:?}"
    );
    assert_eq!(
        lifecycle(&server, &revoked).await,
        Some(revoked_before),
        "the revocation persists"
    );
    assert_eq!(
        revocation(&server, &revoked).await,
        tombstone_before,
        "the tombstone persists"
    );
}

#[tokio::test]
async fn approval_does_not_look_at_format() {
    let server = support::server().await;
    let bytes = pytorch_model(1);
    let (sha256, _) = server.upload("det.pt", &bytes).await;
    let (status, body) = server.bench(&sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "bench record: {body}");
    let token = server.token(&sha256).await;
    let (status, body) = server.approve(&sha256, &token, "bench passed").await;
    assert_eq!(status, StatusCode::OK, "a .pt model approves: {body}");
    assert_eq!(body["model"]["lifecycle"]["approval"]["state"], "approved");

    let mut sim = vehicle(2, seen(report_empty(), 5));
    sim.origin = VehicleKind::Sim;
    server
        .facts
        .set(vec![vehicle(1, seen(report_empty(), 5)), sim]);
    let (status, report) = server
        .get(&format!("/models/{sha256}/compatibility"), OPERATOR)
        .await;
    assert_eq!(status, StatusCode::OK, "compatibility: {report}");
    let rows = report["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 2, "one row per vehicle: {report}");
    for row in rows {
        assert_eq!(
            row["verdict"],
            json!({ "state": "unavailable", "reason": "format_unsupported" }),
            "every vehicle: {row}"
        );
    }

    let deployable = server
        .models
        .gate(&sha256, Target::Real)
        .await
        .expect("the gate does not look at format");
    assert_eq!(deployable.approval_state, ApprovalState::Approved);
}

#[tokio::test]
async fn gate_answers_absent_and_deleted_models() {
    let server = support::server().await;
    for target in [Target::Real, Target::Sim] {
        assert_eq!(
            server.models.gate(UNKNOWN, target).await,
            Err(GateError::UnknownModel),
            "no row and no tombstone, {target:?}"
        );
    }

    let (sha256, _) = server.approved(1).await;
    let (status, body) = server.revoke(&sha256, "withdrawn").await;
    assert_eq!(status, StatusCode::OK, "revoke: {body}");
    let (status, body) = server.archive(&sha256).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "delete: {body}");
    assert_eq!(models_row(&server, &sha256).await, None, "the row is gone");
    let (revoked_at_ms, _) = revocation(&server, &sha256)
        .await
        .expect("the tombstone stays");

    for target in [Target::Real, Target::Sim] {
        assert_eq!(
            server.models.gate(&sha256, target).await,
            Err(GateError::ModelRevoked { revoked_at_ms }),
            "tombstone only, {target:?}"
        );
    }
}

#[tokio::test]
async fn a_passing_gate_hands_out_the_blob() {
    let server = support::server().await;
    let (sha256, size) = server.approved(1).await;

    let deployable = server.models.gate(&sha256, Target::Real).await;
    assert_eq!(
        deployable,
        Ok(DeployableModel {
            sha256: sha256.clone(),
            size,
            path: server.blob(&sha256),
            approval_state: ApprovalState::Approved,
        }),
        "an approved model passes to a real vehicle"
    );
    let path = deployable.unwrap().path;
    assert_eq!(
        std::fs::read(&path).unwrap(),
        onnx_model(1),
        "the path holds the uploaded bytes"
    );
}
