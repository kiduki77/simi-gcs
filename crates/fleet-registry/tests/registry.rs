//! `/api/fleet/v1/vehicles` over HTTP.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_registry::Registry;
use ops_api::Sysid;
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";

/// `x-test-actor: admin` or `operator` is a logged-in user of that role.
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
                role: if name == ADMIN {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Server {
    router: Router,
    registry: Registry,
    store: Store,
}

async fn open(store: &Store) -> Server {
    let registry = Registry::open(store.clone()).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, registry.routes())
        .into_parts();
    Server {
        router,
        registry,
        store: store.clone(),
    }
}

async fn server() -> (Server, TempDir) {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_registry::MIGRATIONS])
        .await
        .unwrap();
    (open(&store).await, dir)
}

impl Server {
    async fn call(
        &self,
        method: &str,
        path: &str,
        actor: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", actor);
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn patch(&self, sysid: u32, body: Value) -> (StatusCode, Value) {
        self.call("PATCH", &format!("/vehicles/{sysid}"), ADMIN, Some(body))
            .await
    }

    async fn audit(&self) -> Vec<(String, String, String)> {
        self.store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT kind, target, params_json FROM audit_events ORDER BY id")?;
                let rows = statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn sysid_251_255_rejected() {
    let (server, _dir) = server().await;
    for sysid in [0, 251, 252, 253, 254, 255] {
        let (status, body) = server.patch(sysid, json!({ "name": "x" })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{sysid}");
        assert_eq!(body["code"], "invalid_sysid", "{sysid}");
    }
    let (status, _) = server.patch(256, json!({ "name": "x" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = server.patch(250, json!({ "name": "last" })).await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = server.call("GET", "/vehicles", ADMIN, None).await;
    assert_eq!(list["vehicles"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn registering_picks_the_first_free_color_and_needs_a_name() {
    let (server, _dir) = server().await;
    let (status, body) = server.patch(3, json!({ "visible": true })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "vehicle_name_required");

    let (_, first) = server.patch(3, json!({ "name": " 알파 " })).await;
    assert_eq!(first["name"], "알파");
    assert_eq!(first["color"], "blue");
    assert_eq!(first["visible"], true);
    let (_, second) = server
        .patch(7, json!({ "name": "브라보", "color": "purple" }))
        .await;
    assert_eq!(second["color"], "purple");
    let (_, third) = server.patch(5, json!({ "name": "찰리" })).await;
    assert_eq!(third["color"], "emerald", "blue and purple are taken");
}

#[tokio::test]
async fn a_patch_changes_only_the_fields_it_names_and_is_audited() {
    let (server, _dir) = server().await;
    server
        .patch(3, json!({ "name": "Alpha", "notes": "frame 2" }))
        .await;
    let (status, changed) = server
        .patch(3, json!({ "color": "red", "visible": false }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(changed["name"], "Alpha");
    assert_eq!(changed["notes"], "frame 2");
    assert_eq!(changed["color"], "red");
    assert_eq!(changed["visible"], false);

    let audit = server.audit().await;
    let kinds: Vec<&str> = audit.iter().map(|(kind, _, _)| kind.as_str()).collect();
    assert_eq!(kinds, ["fleet.registry.register", "fleet.registry.update"]);
    assert_eq!(audit[1].1, "/api/fleet/v1/vehicles/3");
    let params: Value = serde_json::from_str(&audit[1].2).unwrap();
    assert_eq!(params["color"], "red");
    assert_eq!(params["name"], Value::Null);
}

#[tokio::test]
async fn names_are_unique_ignoring_case() {
    let (server, _dir) = server().await;
    server.patch(1, json!({ "name": "Alpha" })).await;
    let (status, body) = server.patch(2, json!({ "name": "ALPHA" })).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "vehicle_name_taken");
    let (status, _) = server.patch(1, json!({ "name": "alpha" })).await;
    assert_eq!(status, StatusCode::OK, "a vehicle may recase its own name");
}

#[tokio::test]
async fn bad_fields_are_refused() {
    let (server, _dir) = server().await;
    let (_, body) = server.patch(1, json!({ "name": "a\u{7}" })).await;
    assert_eq!(body["code"], "invalid_vehicle_name");
    let (_, body) = server
        .patch(1, json!({ "name": "a", "notes": "x".repeat(2001) }))
        .await;
    assert_eq!(body["code"], "vehicle_notes_too_long");
    let (status, _) = server
        .patch(1, json!({ "name": "a", "color": "teal" }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = server.patch(1, json!({ "name": "a", "sysid": 2 })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(server.audit().await.is_empty());
}

#[tokio::test]
async fn operators_read_and_admins_write() {
    let (server, _dir) = server().await;
    let (status, _) = server
        .call(
            "PATCH",
            "/vehicles/1",
            OPERATOR,
            Some(json!({ "name": "a" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, list) = server.call("GET", "/vehicles", OPERATOR, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["can_edit"], false);
    let (_, list) = server.call("GET", "/vehicles", ADMIN, None).await;
    assert_eq!(list["can_edit"], true);
}

#[tokio::test]
async fn the_registry_survives_a_restart_and_names_vehicles() {
    let (server, _dir) = server().await;
    let changes = server.registry.subscribe();
    server
        .patch(4, json!({ "name": "Delta", "color": "cyan" }))
        .await;
    assert!(
        changes.has_changed().unwrap(),
        "subscribers hear the change"
    );
    let four = Sysid::new(4).unwrap();
    assert_eq!(server.registry.name_of(four), "Delta");
    assert_eq!(server.registry.name_of(Sysid::new(9).unwrap()), "9");

    let reopened = open(&server.store).await;
    let (_, list) = reopened.call("GET", "/vehicles", ADMIN, None).await;
    assert_eq!(list["vehicles"][0]["sysid"], 4);
    assert_eq!(list["vehicles"][0]["name"], "Delta");
    assert_eq!(list["vehicles"][0]["color"], "cyan");
    assert_eq!(reopened.registry.name_of(four), "Delta");
}

const QUAD_X: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../design-api/tests/fixtures/quad_x.simidesign"
);

fn quad_x() -> Vec<u8> {
    std::fs::read(QUAD_X).unwrap()
}

impl Server {
    async fn import(&self, actor: &str, file: Vec<u8>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method("POST")
            .uri(format!("{PREFIX}/designs"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", actor)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(file))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn link(&self, sysid: u32, hash: Value) -> (StatusCode, Value) {
        self.call(
            "PUT",
            &format!("/vehicles/{sysid}/design"),
            ADMIN,
            Some(json!({ "content_hash": hash })),
        )
        .await
    }

    async fn audit_kinds(&self) -> Vec<String> {
        self.audit()
            .await
            .into_iter()
            .map(|(kind, _, _)| kind)
            .collect()
    }
}

#[tokio::test]
async fn design_import_verifies_hash() {
    let (server, _dir) = server().await;
    let tampered = String::from_utf8(quad_x())
        .unwrap()
        .replace("\"takeoff_mass_kg\":2.1", "\"takeoff_mass_kg\":1.6");
    assert_ne!(tampered.as_bytes(), quad_x());
    let (status, body) = server.import(ADMIN, tampered.into_bytes()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "design_invalid");
    assert_eq!(body["params"]["problem"], "digest_mismatch");
    let (_, list) = server.call("GET", "/designs", OPERATOR, None).await;
    assert_eq!(list["designs"], json!([]), "a refused file stores nothing");
    assert!(server.audit().await.is_empty());

    let (status, imported) = server.import(ADMIN, quad_x()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(imported["created"], true);
    let design = &imported["design"];
    assert_eq!(design["reference"]["id"], "x500-survey");
    assert_eq!(design["reference"]["revision"], 3);
    assert_eq!(design["name"], "X500 측량형");
    assert_eq!(
        design["airframe"],
        json!({ "class": "multicopter", "layout": "quad_x" })
    );
    assert_eq!(design["takeoff_mass_kg"], 2.1);

    let (status, again) = server.import(ADMIN, quad_x()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["created"], false);
    assert_eq!(again["design"], imported["design"]);
    assert_eq!(server.audit_kinds().await, ["fleet.design.import"]);
}

#[tokio::test]
async fn a_revision_has_one_file() {
    let (server, _dir) = server().await;
    server.import(ADMIN, quad_x()).await;
    let mut design = design_api::read_design(&quad_x()).unwrap().design().clone();
    design.name = "X500 측량형 고친 것".to_owned();
    let changed = design_api::DesignFile::new(design.clone())
        .unwrap()
        .to_bytes();
    let (status, body) = server.import(ADMIN, changed).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "design_revision_conflict");
    assert_eq!(
        body["params"],
        json!({ "design": "x500-survey", "revision": 3 })
    );

    design.revision = 4;
    let next = design_api::DesignFile::new(design).unwrap().to_bytes();
    let (status, _) = server.import(ADMIN, next).await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = server.call("GET", "/designs", OPERATOR, None).await;
    let revisions: Vec<&Value> = list["designs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|design| &design["reference"]["revision"])
        .collect();
    assert_eq!(revisions, [3, 4]);
}

#[tokio::test]
async fn bad_design_files_are_refused() {
    let (server, _dir) = server().await;
    let (status, body) = server
        .import(ADMIN, vec![b' '; design_api::MAX_DESIGN_BYTES + 1])
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["code"], "design_too_large");
    let (status, body) = server.import(ADMIN, b"{}".to_vec()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["params"]["problem"], "not_a_design");
    let (status, _) = server.import(OPERATOR, quad_x()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(server.audit().await.is_empty());
}

#[tokio::test]
async fn a_linked_vehicle_takes_its_stations_from_the_design() {
    let (server, _dir) = server().await;
    server.patch(3, json!({ "name": "Alpha" })).await;
    let (_, imported) = server.import(ADMIN, quad_x()).await;
    let reference = imported["design"]["reference"].clone();
    let hash = reference["content_hash"].clone();

    let (_, none) = server
        .call("GET", "/vehicles/3/design", OPERATOR, None)
        .await;
    assert_eq!(none, json!({ "design": null }), "no design, no stations");

    let (status, vehicle) = server.link(3, hash.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(vehicle["design"], reference);
    assert_eq!(vehicle["name"], "Alpha");

    let (status, linked) = server
        .call("GET", "/vehicles/3/design", OPERATOR, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let stations = &linked["design"]["stations"];
    assert_eq!(stations.as_array().unwrap().len(), 1);
    assert_eq!(stations[0]["id"], "primary");
    assert_eq!(stations[0]["label"], "기체 아래 짐벌 자리");
    assert_eq!(
        stations[0]["part"],
        json!({ "id": "simi-test__cam-1", "revision": 1 })
    );
    let (file, _) = server
        .registry
        .design_of(Sysid::new(3).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        file.to_bytes(),
        quad_x(),
        "the stored copy is the imported file"
    );

    let reopened = open(&server.store).await;
    let (_, list) = reopened.call("GET", "/vehicles", ADMIN, None).await;
    assert_eq!(list["vehicles"][0]["design"], reference);
    let (_, renamed) = reopened.patch(3, json!({ "name": "Alpha 2" })).await;
    assert_eq!(renamed["design"], reference, "a patch keeps the design");

    let (status, unlinked) = reopened.link(3, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unlinked["design"], Value::Null);
    let (_, none) = reopened
        .call("GET", "/vehicles/3/design", OPERATOR, None)
        .await;
    assert_eq!(none["design"], Value::Null);

    let audit = reopened.audit().await;
    let kinds: Vec<&str> = audit.iter().map(|(kind, _, _)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "fleet.registry.register",
            "fleet.design.import",
            "fleet.registry.design",
            "fleet.registry.update",
            "fleet.registry.design",
        ]
    );
    assert_eq!(audit[2].1, "/api/fleet/v1/vehicles/3/design");
    let params: Value = serde_json::from_str(&audit[2].2).unwrap();
    assert_eq!(params["content_hash"], hash);
    assert_eq!(params["revision"], 3);
}

#[tokio::test]
async fn linking_needs_a_registered_vehicle_and_an_imported_design() {
    let (server, _dir) = server().await;
    let (_, imported) = server.import(ADMIN, quad_x()).await;
    let hash = imported["design"]["reference"]["content_hash"].clone();

    let (status, body) = server.link(3, hash.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "vehicle_not_registered");
    let (_, body) = server
        .call("GET", "/vehicles/3/design", OPERATOR, None)
        .await;
    assert_eq!(body["code"], "vehicle_not_registered");

    server.patch(3, json!({ "name": "Alpha" })).await;
    let (status, body) = server.link(3, json!("0".repeat(64))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "design_not_found");
    let (status, body) = server.link(3, json!("ABC")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "invalid_content_hash");
    let (status, _) = server
        .call(
            "PUT",
            "/vehicles/3/design",
            OPERATOR,
            Some(json!({ "content_hash": hash })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        server.audit_kinds().await,
        ["fleet.design.import", "fleet.registry.register"]
    );
}
