//! Payload units and mounts over HTTP.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use catalog_api::{
    CatalogFuture, CatalogRead, CatalogUnavailable, PartDetail, PartKind, PartRef, PartSpec,
    PartSummary,
};
use fleet_registry::{Payloads, Registry};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";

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

/// `cam` and `pod` revision 1 are payloads, `motor` revision 1 is not.
struct FakeCatalog;

impl CatalogRead for FakeCatalog {
    fn parts(
        &self,
        _: Option<PartKind>,
    ) -> CatalogFuture<'_, Result<Vec<PartSummary>, CatalogUnavailable>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn resolve(
        &self,
        part: PartRef,
    ) -> CatalogFuture<'_, Result<Option<PartDetail>, CatalogUnavailable>> {
        let spec = match (part.id.as_str(), part.revision) {
            ("cam" | "pod", 1) => Some(PartSpec::MiscPayload),
            ("motor", 1) => Some(PartSpec::Motor),
            _ => None,
        };
        let detail = spec.map(|spec| PartDetail {
            summary: PartSummary {
                part,
                vendor: "Simi Test".into(),
                model_name: "Test".into(),
                spec,
                has_photo: false,
                shipped_update_available: false,
            },
            source_urls: Vec::new(),
            note: None,
            items: serde_json::Map::new(),
        });
        Box::pin(async move { Ok(detail) })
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
        .migrate(&[simi_http::MIGRATIONS, fleet_registry::MIGRATIONS])
        .await
        .unwrap();
    let registry = Registry::open(store.clone()).await.unwrap();
    let payloads = Payloads::new(registry.clone(), Arc::new(FakeCatalog));
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, registry.routes())
        .nest(PREFIX, payloads.routes())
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
        content_type: &str,
        body: Body,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", actor)
            .header(header::CONTENT_TYPE, content_type)
            .body(body)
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

    async fn call(
        &self,
        method: &str,
        path: &str,
        actor: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        self.send(method, path, actor, "application/json", body)
            .await
    }

    async fn register(&self, sysid: u8, name: &str) {
        let (status, _) = self
            .call(
                "PATCH",
                &format!("/vehicles/{sysid}"),
                ADMIN,
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    async fn unit(&self, part: &str, serial: Option<&str>) -> String {
        let (status, unit) = self
            .call(
                "POST",
                "/payload-units",
                ADMIN,
                Some(json!({ "part": { "id": part, "revision": 1 }, "serial": serial })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{unit}");
        unit["id"].as_str().unwrap().to_owned()
    }

    async fn mount(&self, sysid: u8, body: Value) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("/vehicles/{sysid}/mounts"),
            ADMIN,
            Some(body),
        )
        .await
    }

    async fn mounts(&self, sysid: u8, at: Option<&str>) -> Value {
        let query = at.map_or_else(String::new, |at| format!("?at={}", at.replace('+', "%2B")));
        let (status, body) = self
            .call(
                "GET",
                &format!("/vehicles/{sysid}/mounts{query}"),
                OPERATOR,
                None,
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

fn units_on(mounts: &Value) -> Vec<(String, String)> {
    mounts["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mount| {
            (
                mount["station"].as_str().unwrap().to_owned(),
                mount["unit"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn admins_register_payload_units_of_catalog_payload_parts() {
    let server = server().await;
    let id = server.unit("cam", Some("  SN-1 ")).await;

    let (status, list) = server.call("GET", "/payload-units", OPERATOR, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["can_edit"], false);
    assert_eq!(list["units"][0]["id"], id.as_str());
    assert_eq!(list["units"][0]["serial"], "SN-1", "serials are trimmed");
    assert_eq!(list["units"][0]["kind"], "misc_payload");

    let input = |part: &str, revision: u32, serial: &str| json!({ "part": { "id": part, "revision": revision }, "serial": serial });
    for (body, status, code) in [
        (
            input("cam", 1, "SN-1"),
            StatusCode::CONFLICT,
            "serial_taken",
        ),
        (
            input("motor", 1, ""),
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_a_payload_part",
        ),
        (
            input("cam", 2, ""),
            StatusCode::UNPROCESSABLE_ENTITY,
            "part_not_found",
        ),
        (
            input("cam", 1, &"9".repeat(101)),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_serial",
        ),
    ] {
        let (got, error) = server
            .call("POST", "/payload-units", ADMIN, Some(body.clone()))
            .await;
        assert_eq!(
            (got, error["code"].as_str()),
            (status, Some(code)),
            "{body}"
        );
    }
    let (status, _) = server
        .call(
            "POST",
            "/payload-units",
            OPERATOR,
            Some(input("pod", 1, "")),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let same_serial_other_part = server.unit("pod", Some("SN-1")).await;
    assert_ne!(same_serial_other_part, id);

    let (status, changed) = server
        .call(
            "PUT",
            &format!("/payload-units/{id}"),
            ADMIN,
            Some(json!({ "part": { "id": "cam", "revision": 1 }, "notes": "lens cleaned" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(changed["serial"], Value::Null);
    assert_eq!(changed["notes"], "lens cleaned");

    let (status, _) = server
        .call("DELETE", &format!("/payload-units/{id}"), ADMIN, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = server
        .call("DELETE", &format!("/payload-units/{id}"), ADMIN, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a removed unit is gone");
    let (_, list) = server.call("GET", "/payload-units", ADMIN, None).await;
    assert_eq!(list["units"].as_array().unwrap().len(), 1);

    let audit = server.audit().await;
    let kinds: Vec<&str> = audit.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "fleet.payload_unit.create",
            "fleet.payload_unit.create",
            "fleet.payload_unit.update",
            "fleet.payload_unit.remove",
        ]
    );
    assert_eq!(audit[0].1["has_serial"], true);
    assert!(
        !audit[0].1.to_string().contains("SN-1"),
        "the serial stays out of the audit log"
    );
}

#[tokio::test]
async fn mounts_at_time() {
    let server = server().await;
    server.register(3, "Alpha").await;
    let cam = server.unit("cam", None).await;
    let pod = server.unit("pod", None).await;

    let empty = server.mounts(3, None).await;
    let stations: Vec<&str> = empty["stations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|station| station["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        stations,
        ["primary", "secondary"],
        "two stations without a design"
    );
    assert!(empty["mounts"].as_array().unwrap().is_empty());

    let (status, first) = server
        .mount(3, json!({ "station": "primary", "unit": cam }))
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(
        first["mount"]["component"], 100,
        "the camera component by default"
    );
    assert_eq!(first["mount"]["mounted_by"], "user:admin");
    assert_eq!(first["replaced"], Value::Null);
    let first_at = first["mount"]["mounted_at"].as_str().unwrap().to_owned();

    let (status, again) = server
        .mount(3, json!({ "station": "primary", "unit": cam }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        again["mount"], first["mount"],
        "mounting again changes nothing"
    );

    // Mount times are the audit log's milliseconds; steps one apart get distinct times.
    let tick = || tokio::time::sleep(std::time::Duration::from_millis(3));
    tick().await;
    let (status, swap) = server
        .mount(
            3,
            json!({ "station": "primary", "unit": pod, "component": 154 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{swap}");
    assert_eq!(swap["replaced"]["id"], first["mount"]["id"]);
    let swap_at = swap["mount"]["mounted_at"].as_str().unwrap().to_owned();
    assert_eq!(
        swap["replaced"]["unmounted"]["at"], swap_at,
        "the old unit leaves as the new one arrives"
    );

    tick().await;
    let (status, ended) = server
        .call(
            "POST",
            &format!("/mounts/{}/unmount", swap["mount"]["id"].as_str().unwrap()),
            ADMIN,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let ended_at = ended["unmounted"]["at"].as_str().unwrap().to_owned();
    assert!(ended_at >= swap_at);
    let (_, ended_again) = server
        .call(
            "POST",
            &format!("/mounts/{}/unmount", swap["mount"]["id"].as_str().unwrap()),
            ADMIN,
            None,
        )
        .await;
    assert_eq!(ended_again, ended, "unmounting twice records one end time");

    assert_eq!(
        units_on(&server.mounts(3, Some(&first_at)).await),
        [("primary".to_owned(), cam.clone())]
    );
    assert_eq!(
        units_on(&server.mounts(3, Some(&swap_at)).await),
        [("primary".to_owned(), pod.clone())]
    );
    assert!(units_on(&server.mounts(3, Some(&ended_at)).await).is_empty());
    assert!(
        units_on(&server.mounts(3, Some("2026-01-01T09:00:00+09:00")).await).is_empty(),
        "nothing before the first mount"
    );
    assert!(units_on(&server.mounts(3, None).await).is_empty());
    let (status, error) = server
        .call("GET", "/vehicles/3/mounts?at=yesterday", OPERATOR, None)
        .await;
    assert_eq!(
        (status, error["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_time"))
    );

    let audit = server.audit().await;
    let mounts: Vec<&Value> = audit
        .iter()
        .filter(|(kind, _)| kind.starts_with("fleet.payload."))
        .map(|(_, params)| params)
        .collect();
    assert_eq!(mounts.len(), 3, "a repeated mount writes no row");
    assert!(mounts.iter().all(|params| params["sysid"] == 3));
}

#[tokio::test]
async fn mounts_refuse_what_cannot_be() {
    let server = server().await;
    server.register(3, "Alpha").await;
    server.register(4, "Bravo").await;
    let cam = server.unit("cam", None).await;

    for (sysid, body, status, code) in [
        (
            3,
            json!({ "station": "primary", "unit": cam, "component": 0 }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_component",
        ),
        (
            3,
            json!({ "station": "belly", "unit": cam }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "station_not_offered",
        ),
        (
            5,
            json!({ "station": "primary", "unit": cam }),
            StatusCode::NOT_FOUND,
            "vehicle_not_registered",
        ),
        (
            3,
            json!({ "station": "primary", "unit": "00000000-0000-4000-8000-000000000000" }),
            StatusCode::NOT_FOUND,
            "payload_unit_not_found",
        ),
    ] {
        let (got, error) = server.mount(sysid, body.clone()).await;
        assert_eq!(
            (got, error["code"].as_str()),
            (status, Some(code)),
            "{body}"
        );
    }

    let (status, _) = server
        .mount(3, json!({ "station": "primary", "unit": cam }))
        .await;
    assert_eq!(status, StatusCode::OK);
    for (sysid, station) in [(4, "primary"), (3, "secondary")] {
        let (status, error) = server
            .mount(sysid, json!({ "station": station, "unit": cam }))
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{sysid} {station}");
        assert_eq!(error["code"], "payload_unit_mounted");
        assert_eq!(error["params"], json!({ "sysid": 3, "station": "primary" }));
    }
    let (status, error) = server
        .call("DELETE", &format!("/payload-units/{cam}"), ADMIN, None)
        .await;
    assert_eq!(
        (status, error["code"].as_str()),
        (StatusCode::CONFLICT, Some("payload_unit_mounted"))
    );
    let (status, error) = server
        .call(
            "PUT",
            &format!("/payload-units/{cam}"),
            ADMIN,
            Some(json!({ "part": { "id": "pod", "revision": 1 } })),
        )
        .await;
    assert_eq!(
        (status, error["code"].as_str()),
        (StatusCode::CONFLICT, Some("payload_unit_mounted")),
        "a mounted unit keeps the part it was mounted as"
    );
    let (status, _) = server
        .call(
            "POST",
            "/vehicles/3/mounts",
            OPERATOR,
            Some(json!({ "station": "secondary", "unit": cam })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_database_keeps_one_place_per_unit_and_never_rewrites_history() {
    let server = server().await;
    server.register(3, "Alpha").await;
    let cam = server.unit("cam", None).await;
    let pod = server.unit("pod", None).await;
    let (_, first) = server
        .mount(3, json!({ "station": "primary", "unit": cam }))
        .await;
    let first_id = first["mount"]["id"].as_str().unwrap().to_owned();
    server
        .call("POST", &format!("/mounts/{first_id}/unmount"), ADMIN, None)
        .await;
    server
        .mount(3, json!({ "station": "primary", "unit": pod }))
        .await;

    let insert = |unit: String, station: &'static str| {
        let id = format!("00000000-0000-4000-8000-{:012}", station.len());
        move |tx: &simi_store::rusqlite::Transaction<'_>| {
            tx.execute(
                "INSERT INTO mounts (id, sysid, station, unit, part_id, part_revision, component, \
                 mounted_at, mounted_by) \
                 VALUES (?1, 3, ?2, ?3, 'cam', 1, 100, '2026-12-08T00:00:00.000Z', 'user:x')",
                (id, station, unit),
            )
            .map_err(StoreError::from)
        }
    };
    let on_two_stations = server
        .store
        .write(Durability::Normal, {
            let pod = pod.clone();
            insert(pod, "secondary")
        })
        .await;
    assert!(
        on_two_stations.is_err(),
        "a unit is on one station at a time"
    );
    let two_on_one_station = server
        .store
        .write(Durability::Normal, insert(cam.clone(), "primary"))
        .await;
    assert!(
        two_on_one_station.is_err(),
        "a station holds one unit at a time"
    );

    for statement in [
        "UPDATE mounts SET unmounted_at = '2030-01-01T00:00:00.000Z' WHERE id = ?1",
        "UPDATE mounts SET station = 'secondary' WHERE id = ?1",
        "DELETE FROM mounts WHERE id = ?1",
    ] {
        let id = first_id.clone();
        let rewritten = server
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(statement, [id]).map_err(StoreError::from)
            })
            .await;
        assert!(rewritten.is_err(), "{statement}");
    }
}

const QUAD_X: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../design-api/tests/fixtures/quad_x.simidesign"
);

#[tokio::test]
async fn a_designed_vehicle_offers_its_design_stations() {
    let server = server().await;
    server.register(3, "Alpha").await;
    let (status, imported) = server
        .send(
            "POST",
            "/designs",
            ADMIN,
            "application/octet-stream",
            Body::from(std::fs::read(QUAD_X).unwrap()),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let hash = imported["design"]["reference"]["content_hash"].clone();
    server
        .call(
            "PUT",
            "/vehicles/3/design",
            ADMIN,
            Some(json!({ "content_hash": hash })),
        )
        .await;

    let mounts = server.mounts(3, None).await;
    assert_eq!(
        mounts["stations"],
        json!([{
            "id": "primary",
            "label": "기체 아래 짐벌 자리",
            "part": { "id": "simi-test__cam-1", "revision": 1 },
        }])
    );
    let cam = server.unit("cam", None).await;
    let (status, error) = server
        .mount(3, json!({ "station": "secondary", "unit": cam }))
        .await;
    assert_eq!(
        (status, error["code"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("station_not_offered")
        ),
        "the design has no secondary station"
    );
    let (status, _) = server
        .mount(3, json!({ "station": "primary", "unit": cam }))
        .await;
    assert_eq!(status, StatusCode::OK);
}

/// C24. A time that has the RFC 3339 shape but names no real instant is refused, so SQLite never
/// turns the model's 24:00 or 30 February into a time the route then answers with.
#[tokio::test]
async fn a_mounts_time_that_is_no_real_instant_is_refused() {
    let server = server().await;
    for at in [
        "2026-10-19T24:00:00%2B09:00",
        "2026-02-30T00:00:00%2B09:00",
        "2026-10-19T23:59:60Z",
        "2026-13-01T00:00:00Z",
        "2026-10-19T09:60:00Z",
    ] {
        let (status, error) = server
            .call(
                "GET",
                &format!("/vehicles/3/mounts?at={at}"),
                OPERATOR,
                None,
            )
            .await;
        assert_eq!(
            (status, error["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_time")),
            "{at}"
        );
    }
    let (status, mounts) = server
        .call(
            "GET",
            "/vehicles/3/mounts?at=2026-10-19T00:00:00%2B09:00",
            OPERATOR,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{mounts}");
    assert_eq!(mounts["at"], "2026-10-18T15:00:00.000Z");
}

/// C26. A time with more than three fraction digits is refused: the route never rounds a time a
/// caller wrote.
#[tokio::test]
async fn a_mounts_time_finer_than_a_millisecond_is_refused() {
    let server = server().await;
    for at in [
        "2026-10-18T15:00:00.0005Z",
        "2026-10-18T15:00:00.0009Z",
        "2026-10-19T00:00:00.0009%2B09:00",
        "2026-10-18T15:00:00.1234567890Z",
    ] {
        let (status, error) = server
            .call(
                "GET",
                &format!("/vehicles/3/mounts?at={at}"),
                OPERATOR,
                None,
            )
            .await;
        assert_eq!(
            (status, error["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_time")),
            "{at}"
        );
    }
}

/// C27. The route answers with the time it read, in the one canonical form the assistant compares
/// arguments by.
#[tokio::test]
async fn a_mounts_time_comes_back_in_the_shared_canonical_form() {
    let server = server().await;
    for at in [
        "2026-10-19T00:00:00+09:00",
        "2026-10-18T15:00:00.5Z",
        "2026-10-19T00:30:00.999+09:30",
        "2026-10-19T06:00:00+15:00",
        "2026-10-18T05:00:00-10:00",
    ] {
        let mounts = server.mounts(3, Some(at)).await;
        assert_eq!(
            mounts["at"].as_str(),
            simi_http::canonical_instant(at)
                .as_ref()
                .map(simi_http::CanonicalInstant::as_str),
            "{at}"
        );
    }
}
