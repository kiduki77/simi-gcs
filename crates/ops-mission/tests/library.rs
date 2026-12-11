//! The mission library over HTTP: saves, conflicts, revisions, revert, move, delete, export and
//! import, each with its audit row.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use ops_mission::Library;
use ops_mission::http::FenceSource;
use ops_mission::validate::PlanFences;
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/ops/v1";

/// `x-test-actor: <name>` is a logged-in operator of that name.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: 1,
                username: name.to_owned(),
                role: Role::Operator,
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct NoFences;

impl FenceSource for NoFences {
    fn plan_fences(&self) -> PlanFences {
        PlanFences::Loaded(Vec::new())
    }
}

struct Server {
    router: Router,
    store: Store,
    _dir: TempDir,
}

async fn server() -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_mission::MIGRATIONS])
        .await
        .unwrap();
    let library = Library::new(store.clone());
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(
            PREFIX,
            ops_mission::library_http::routes(library, Arc::new(NoFences)),
        )
        .into_parts();
    Server {
        router,
        store,
        _dir: dir,
    }
}

impl Server {
    async fn send(
        &self,
        method: &str,
        path: &str,
        actor: &str,
        body: Body,
        json: bool,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", actor);
        if json {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        match body {
            Some(body) => {
                self.send(method, path, "kim", Body::from(body.to_string()), true)
                    .await
            }
            None => self.send(method, path, "kim", Body::empty(), false).await,
        }
    }

    async fn import(&self, query: &str, bytes: Vec<u8>) -> (StatusCode, Value) {
        self.send(
            "POST",
            &format!("/missions/import?{query}"),
            "kim",
            Body::from(bytes),
            false,
        )
        .await
    }

    async fn create(&self, plan: Value) -> Value {
        let (status, body) = self
            .call(
                "POST",
                "/missions",
                Some(json!({ "folder": null, "plan": plan })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn audit(&self) -> Vec<(String, Value)> {
        self.store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT kind, params_json FROM audit_events ORDER BY id")?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(kind, params)| (kind, serde_json::from_str(&params).unwrap()))
            .collect()
    }
}

fn alt(m: f64) -> Value {
    json!({ "m": m, "frame": "relative" })
}

/// The safety profile is written back with every field (G4-22 D1), so the plan sent spells them
/// out to compare equal with what comes back.
fn plan(name: &str, waypoint_alt: f64) -> Value {
    let safety = json!({ "rtl_alt_m": null, "rally": [], "link_loss": null, "battery": null, "fence_action": null });
    json!({
        "version": 1, "name": name, "fences": [], "safety": safety, "lanes": [],
        "head": [
            { "id": "t", "item": { "kind": "takeoff", "alt": alt(20.0) } },
            { "id": "w", "item": { "kind": "waypoint", "at": { "lat_deg": 36.351, "lon_deg": 127.381 },
                                   "alt": alt(waypoint_alt), "hold_s": 0.0, "accept_radius_m": 0.0 } },
        ],
        "tail": [{ "id": "end", "item": { "kind": "rtl" } }],
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_patch_conflicts() {
    let server = Arc::new(server().await);
    let created = server.create(plan("patrol", 30.0)).await;
    let key = created["key"].as_str().unwrap().to_owned();
    assert_eq!(created["revision"], 1);

    let edit = |alt_m: f64| {
        let server = Arc::clone(&server);
        let path = format!("/missions/{key}");
        tokio::spawn(async move {
            server
                .call(
                    "PATCH",
                    &path,
                    Some(json!({ "base_revision": 1, "plan": plan("patrol", alt_m) })),
                )
                .await
        })
    };
    let (a, b) = tokio::join!(edit(40.0), edit(50.0));
    let mut answers = [a.unwrap(), b.unwrap()];
    answers.sort_by_key(|(status, _)| status.as_u16());
    let [(won, saved), (lost, refused)] = answers;
    assert_eq!(won, StatusCode::OK, "{saved}");
    assert_eq!(saved["revision"], 2);
    assert_eq!(lost, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "revision_conflict");
    assert_eq!(refused["params"]["current_revision"], 2);

    let (_, current) = server.call("GET", &format!("/missions/{key}"), None).await;
    assert_eq!(
        current["plan"], saved["plan"],
        "the refused edit changed nothing"
    );
    let (_, revisions) = server
        .call("GET", &format!("/missions/{key}/revisions"), None)
        .await;
    assert_eq!(revisions["revisions"].as_array().unwrap().len(), 2);
    let kinds: Vec<String> = server
        .audit()
        .await
        .into_iter()
        .map(|(kind, _)| kind)
        .collect();
    assert_eq!(kinds, ["ops.mission.create", "ops.mission.update"]);
}

#[tokio::test]
async fn revert_creates_new_revision() {
    let server = server().await;
    let key = server.create(plan("survey", 30.0)).await["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = format!("/missions/{key}");
    let (status, _) = server
        .call(
            "PATCH",
            &path,
            Some(json!({ "base_revision": 1, "plan": plan("survey", 60.0) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, reverted) = server
        .call(
            "POST",
            &format!("{path}/revert"),
            Some(json!({ "base_revision": 2, "revision": 1 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reverted}");
    assert_eq!(reverted["revision"], 3);
    assert_eq!(reverted["plan"], plan("survey", 30.0));

    let (_, revisions) = server.call("GET", &format!("{path}/revisions"), None).await;
    let numbers: Vec<(u64, Value)> = revisions["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["revision"].as_u64().unwrap(), r["reverted_from"].clone()))
        .collect();
    assert_eq!(numbers, [(3, json!(1)), (2, Value::Null), (1, Value::Null)]);
    let (_, second) = server
        .call("GET", &format!("{path}/revisions/2"), None)
        .await;
    assert_eq!(
        second["plan"],
        plan("survey", 60.0),
        "revision 2 is unchanged"
    );
    assert_eq!(second["saved_by"], "kim");

    let (status, stale) = server
        .call(
            "POST",
            &format!("{path}/revert"),
            Some(json!({ "base_revision": 2, "revision": 1 })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(stale["params"]["current_revision"], 3);
    let (status, missing) = server
        .call(
            "POST",
            &format!("{path}/revert"),
            Some(json!({ "base_revision": 3, "revision": 9 })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["code"], "unknown_revision");

    let audit = server.audit().await;
    let (kind, params) = audit.last().unwrap();
    assert_eq!(kind, "ops.mission.revert");
    assert_eq!(params["reverted_from"], 1);
    assert_eq!(params["revision"], 3);
}

#[tokio::test]
async fn invalid_plans_are_refused_with_their_issues_and_not_stored() {
    let server = server().await;
    let mut no_end = plan("draft", 30.0);
    no_end["tail"] = json!([]);
    let (status, body) = server
        .call(
            "POST",
            "/missions",
            Some(json!({ "folder": null, "plan": no_end })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "invalid_mission");
    assert_eq!(body["params"]["issues"][0]["code"], "end_missing");

    let mut low = plan("draft", 30.0);
    low["head"][1]["item"]["alt"]["m"] = json!(0.5);
    let (status, body) = server
        .call(
            "POST",
            "/missions",
            Some(json!({ "folder": null, "plan": low })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["params"]["issues"][0]["code"], "value_out_of_range");
    assert_eq!(body["params"]["issues"][0]["severity"], "error");

    let (status, body) = server
        .call(
            "POST",
            "/missions",
            Some(json!({ "folder": null, "plan": plan("  ", 30.0) })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "invalid_mission_name");

    let (_, list) = server.call("GET", "/missions", None).await;
    assert_eq!(list["missions"], json!([]));
    assert!(
        server.audit().await.is_empty(),
        "refused saves write nothing"
    );
}

#[tokio::test]
async fn move_and_delete_keep_the_revisions() {
    let server = server().await;
    let key = server.create(plan("north", 30.0)).await["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = format!("/missions/{key}");
    let (status, moved) = server
        .call(
            "POST",
            &format!("{path}/move"),
            Some(json!({ "folder": "site A" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["folder"], "site A");
    assert_eq!(moved["revision"], 1, "a move is not a revision");

    let (status, _) = server.call("DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, list) = server.call("GET", "/missions", None).await;
    assert_eq!(list["missions"], json!([]));
    let (status, gone) = server.call("GET", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(gone["code"], "unknown_mission");
    let (status, _) = server.call("DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let kept: i64 = server
        .store
        .read(move |conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT count(*) FROM mission_revisions WHERE key = ?1",
                [&key],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(kept, 1);
    let audit = server.audit().await;
    assert_eq!(audit[1].0, "ops.mission.move");
    assert_eq!(audit[1].1["folder"], "site A");
    assert_eq!(audit[2].0, "ops.mission.delete");
}

#[tokio::test]
async fn export_and_import_round_trip_through_both_formats() {
    let server = server().await;
    let key = server.create(plan("loop", 30.0)).await["key"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, simi) = server
        .call("GET", &format!("/missions/{key}/export?format=simi"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{simi}");
    assert_eq!(simi, plan("loop", 30.0));
    let (status, imported) = server
        .import("format=simi&folder=copies", simi.to_string().into_bytes())
        .await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(
        imported["mission"]["name"], "loop (2)",
        "a taken name gets a suffix"
    );
    assert_eq!(imported["mission"]["folder"], "copies");

    let (status, qgc) = server
        .call("GET", &format!("/missions/{key}/export?format=qgc"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{qgc}");
    assert_eq!(qgc["fileType"], "Plan");
    assert_eq!(qgc["mission"]["items"].as_array().unwrap().len(), 3);
    let (status, from_qgc) = server
        .import("format=qgc&name=from%20qgc", qgc.to_string().into_bytes())
        .await;
    assert_eq!(status, StatusCode::OK, "{from_qgc}");
    let new_key = from_qgc["mission"]["key"].as_str().unwrap();
    let (_, again) = server
        .call(
            "GET",
            &format!("/missions/{new_key}/export?format=qgc"),
            None,
        )
        .await;
    assert_eq!(again["mission"]["items"], qgc["mission"]["items"]);

    let kinds: Vec<String> = server
        .audit()
        .await
        .into_iter()
        .map(|(kind, _)| kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "ops.mission.create",
            "ops.mission.import",
            "ops.mission.import"
        ]
    );
}

#[tokio::test]
async fn untrusted_files_are_refused_with_typed_errors() {
    let server = server().await;
    let (status, body) = server
        .import("format=qgc&name=x", b"{\"fileType\":".to_vec())
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "import_not_json");

    let (status, body) = server
        .import(
            "format=qgc&name=x",
            br#"{"fileType":"Plan","version":1,"mission":{"version":2,"items":"no"}}"#.to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "qgc_malformed");

    let (status, body) = server
        .import("format=qgc", br#"{"fileType":"Plan"}"#.to_vec())
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "import_name_required");

    let (status, body) = server
        .import("format=simi", br#"{"version":2}"#.to_vec())
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "import_plan_invalid");

    let (status, body) = server
        .import(
            "format=simi",
            vec![b' '; ops_mission::file::MAX_IMPORT_BYTES + 1],
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["code"], "import_too_large");
    assert!(server.audit().await.is_empty());
}

#[test]
fn library_error_situations_are_mission_rows_of_the_error_table() {
    use ops_mission::library::LibraryError;
    use simi_http::DomainError;
    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let rows: Vec<&str> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            (columns[3] == "mission").then_some(columns[0])
        })
        .collect();
    for situation in LibraryError::situations() {
        assert!(
            rows.contains(situation),
            "{situation} is not a mission row of table.tsv"
        );
    }
}
