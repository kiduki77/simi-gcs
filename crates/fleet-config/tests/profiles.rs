//! Site and RTK profiles over HTTP.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_config::Profiles;
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_secrets::Secrets;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";
const PASSWORD: &str = "Caster-Pa55-7f3a9c";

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
    store: Store,
    dir: TempDir,
}

impl Server {
    fn secrets(&self) -> PathBuf {
        self.dir.path().join("gcs-secrets.json")
    }

    async fn call(
        &self,
        actor: &str,
        method: &str,
        path: &str,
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

    async fn admin(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.call(ADMIN, method, path, body).await
    }
}

async fn open(dir: TempDir) -> Server {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_config::MIGRATIONS])
        .await
        .unwrap();
    let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
    let profiles = Profiles::open(store.clone(), secrets).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, profiles.routes())
        .into_parts();
    Server { router, store, dir }
}

async fn server() -> Server {
    open(TempDir::new().unwrap()).await
}

fn caster(name: &str) -> Value {
    json!({ "name": name, "caster": "rtk.example.net", "mountpoint": "RTCM32", "username": "surveyor" })
}

#[tokio::test]
async fn operators_read_and_admins_write_site_profiles() {
    let server = server().await;
    let (status, _) = server
        .call(
            OPERATOR,
            "POST",
            "/site-profiles",
            Some(json!({ "name": "Pier" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, pier) = server
        .admin(
            "POST",
            "/site-profiles",
            Some(json!({ "name": "Pier", "is_default": true })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{pier}");
    assert_eq!(pier["vehicle_naming"], "Survey-{n}");
    assert_eq!(pier["video_enabled"], true);
    assert_eq!(pier["is_default"], true);
    let (_, field) = server
        .admin(
            "POST",
            "/site-profiles",
            Some(json!({ "name": "Field", "is_default": true })),
        )
        .await;

    let (status, list) = server.call(OPERATOR, "GET", "/site-profiles", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["can_edit"], false);
    let defaults: Vec<&Value> = list["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|site| site["is_default"] == true)
        .collect();
    assert_eq!(defaults.len(), 1, "one default site: {list}");
    assert_eq!(defaults[0]["id"], field["id"]);

    let (status, error) = server
        .admin("POST", "/site-profiles", Some(json!({ "name": "pier" })))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "site_profile_name_taken");
    let (status, error) = server
        .admin(
            "POST",
            "/site-profiles",
            Some(json!({ "name": "Dock", "vehicle_naming": "Dock" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["params"]["field"], "vehicle_naming");

    let path = format!("/site-profiles/{}", pier["id"].as_str().unwrap());
    let (status, renamed) = server
        .admin(
            "PUT",
            &path,
            Some(json!({ "name": "North pier", "video_record": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["name"], "North pier");
    assert_eq!(renamed["video_record"], true);
    assert_eq!(renamed["created_at"], pier["created_at"]);
}

#[tokio::test]
async fn deleting_a_site_names_its_vehicles_and_asks_where_they_go() {
    let server = server().await;
    let (_, pier) = server
        .admin("POST", "/site-profiles", Some(json!({ "name": "Pier" })))
        .await;
    let (_, field) = server
        .admin("POST", "/site-profiles", Some(json!({ "name": "Field" })))
        .await;
    let pier_id = pier["id"].as_str().unwrap();
    let field_id = field["id"].as_str().unwrap();
    for sysid in [3, 7] {
        let (status, assigned) = server
            .admin(
                "PUT",
                &format!("/vehicles/{sysid}/site-profile"),
                Some(json!({ "site_profile": pier_id })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{assigned}");
    }
    let (status, _) = server
        .admin(
            "PUT",
            "/vehicles/251/site-profile",
            Some(json!({ "site_profile": pier_id })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (_, read) = server
        .admin("GET", &format!("/site-profiles/{pier_id}"), None)
        .await;
    assert_eq!(read["vehicles"], json!([3, 7]));

    let (status, error) = server
        .admin("DELETE", &format!("/site-profiles/{pier_id}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "site_profile_in_use");
    assert_eq!(error["params"]["vehicles"], json!([3, 7]));

    let (status, deleted) = server
        .admin(
            "DELETE",
            &format!("/site-profiles/{pier_id}?move_vehicles_to={field_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["vehicles"], json!([3, 7]));
    let (_, field) = server
        .admin("GET", &format!("/site-profiles/{field_id}"), None)
        .await;
    assert_eq!(field["vehicles"], json!([3, 7]));

    let (status, deleted) = server
        .admin(
            "DELETE",
            &format!("/site-profiles/{field_id}?release_vehicles=true"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    let (_, list) = server.admin("GET", "/site-profiles", None).await;
    assert_eq!(list["profiles"], json!([]));
    let (status, _) = server
        .admin("GET", &format!("/site-profiles/{pier_id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn rtk_profiles_keep_the_password_write_only() {
    let server = server().await;
    let mut body = caster("Base A");
    body["password"] = json!({ "action": "set", "value": PASSWORD });
    let (status, created) = server.admin("POST", "/rtk-profiles", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["port"], 2101);
    assert_eq!(created["password"]["version"], 1);
    assert!(!created.to_string().contains(PASSWORD));
    let path = format!("/rtk-profiles/{}", created["id"].as_str().unwrap());

    let (_, kept) = server.admin("PUT", &path, Some(caster("Base A"))).await;
    assert_eq!(kept["password"]["version"], 1);
    let mut changed = caster("Base A");
    changed["password"] = json!({ "action": "set", "value": "another-one" });
    let (_, changed) = server.admin("PUT", &path, Some(changed)).await;
    assert_eq!(changed["password"]["version"], 2);
    let mut cleared = caster("Base A");
    cleared["password"] = json!({ "action": "clear" });
    let (_, cleared) = server.admin("PUT", &path, Some(cleared)).await;
    assert_eq!(cleared["password"], Value::Null);

    for (field, value) in [
        ("caster", json!("user:pass@rtk.example.net")),
        ("caster", json!("http://rtk.example.net")),
        ("port", json!(0)),
        ("mountpoint", json!("")),
        ("username", json!("user:name")),
    ] {
        let mut body = caster("Base B");
        body[field] = value;
        let (status, error) = server.admin("POST", "/rtk-profiles", Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
        assert_eq!(error["params"]["field"], field);
    }
    let (status, error) = server
        .admin("POST", "/rtk-profiles", Some(caster("base a")))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "rtk_profile_name_taken");
}

#[tokio::test]
async fn a_kept_password_never_goes_to_a_new_caster() {
    let server = server().await;
    let mut body = caster("Base A");
    body["password"] = json!({ "action": "set", "value": PASSWORD });
    let (_, created) = server.admin("POST", "/rtk-profiles", Some(body)).await;
    let path = format!("/rtk-profiles/{}", created["id"].as_str().unwrap());
    server
        .admin("POST", "/rtk-profiles", Some(caster("Base B")))
        .await;

    for (field, value) in [("caster", json!("evil.example.net")), ("port", json!(2102))] {
        let mut moved = caster("Base A");
        moved[field] = value;
        let (status, error) = server.admin("PUT", &path, Some(moved)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
        assert_eq!(error["code"], "password_required_for_new_host");
    }
    let mut renamed_case = caster("Base A");
    renamed_case["caster"] = json!("RTK.example.net");
    let (status, _) = server.admin("PUT", &path, Some(renamed_case)).await;
    assert_eq!(status, StatusCode::OK);

    let mut refused = caster("Base B");
    refused["password"] = json!({ "action": "set", "value": "another-one" });
    let (status, _) = server.admin("PUT", &path, Some(refused)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, unchanged) = server.admin("GET", &path, None).await;
    assert_eq!(unchanged["password"]["version"], 1);
    let secrets = std::fs::read_to_string(server.secrets()).unwrap();
    assert!(secrets.contains(PASSWORD) && !secrets.contains("another-one"));

    let mut moved = caster("Base A");
    moved["caster"] = json!("other.example.net");
    moved["password"] = json!({ "action": "set", "value": "another-one" });
    let (status, moved) = server.admin("PUT", &path, Some(moved)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(moved["caster"], "other.example.net");
    assert_eq!(moved["password"]["version"], 2);
}

#[tokio::test]
async fn deleting_an_rtk_profile_a_site_uses_needs_confirmation() {
    let server = server().await;
    let mut body = caster("Base A");
    body["password"] = json!({ "action": "set", "value": PASSWORD });
    let (_, rtk) = server.admin("POST", "/rtk-profiles", Some(body)).await;
    let rtk_id = rtk["id"].as_str().unwrap();
    let (status, site) = server
        .admin(
            "POST",
            "/site-profiles",
            Some(json!({ "name": "Pier", "rtk_required": true, "rtk_profile": rtk_id })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    let (_, read) = server
        .admin("GET", &format!("/rtk-profiles/{rtk_id}"), None)
        .await;
    assert_eq!(read["sites"], json!([site["id"]]));

    let (status, error) = server
        .admin("DELETE", &format!("/rtk-profiles/{rtk_id}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "rtk_profile_in_use");
    assert_eq!(error["params"]["sites"], json!([site["id"]]));

    let (status, deleted) = server
        .admin(
            "DELETE",
            &format!("/rtk-profiles/{rtk_id}?release_sites=true"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["released_sites"], json!([site["id"]]));
    let (_, site) = server
        .admin(
            "GET",
            &format!("/site-profiles/{}", site["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(site["rtk_profile"], Value::Null);
    assert_eq!(site["rtk_required"], true);
    let secrets = std::fs::read_to_string(server.secrets()).unwrap();
    assert!(
        !secrets.contains(PASSWORD),
        "the password goes with the profile"
    );

    let (status, error) = server
        .admin(
            "POST",
            "/site-profiles",
            Some(json!({ "name": "Field", "rtk_profile": rtk_id })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["params"]["field"], "rtk_profile");
}

#[tokio::test]
async fn rtk_password_not_in_db() {
    let server = server().await;
    let mut body = caster("Base A");
    body["password"] = json!({ "action": "set", "value": PASSWORD });
    let (status, created) = server.admin("POST", "/rtk-profiles", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, listed) = server.admin("GET", "/rtk-profiles", None).await;
    assert!(!listed.to_string().contains(PASSWORD));
    assert_eq!(listed["profiles"][0]["password"]["version"], 1);

    let secrets: Value =
        serde_json::from_str(&std::fs::read_to_string(server.secrets()).unwrap()).unwrap();
    let key = format!("secret://rtk/{}", created["id"].as_str().unwrap());
    assert_eq!(secrets[&key]["value"], PASSWORD);

    let Server { store, dir, router } = server;
    drop(router);
    store.close().await.unwrap();
    let mut scanned = 0;
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("gcs.db") {
            let bytes = std::fs::read(&path).unwrap();
            let found = bytes
                .windows(PASSWORD.len())
                .any(|window| window == PASSWORD.as_bytes());
            assert!(!found, "the password is in {name}");
            scanned += 1;
        }
    }
    assert!(scanned >= 1);
}

#[tokio::test]
async fn opening_drops_passwords_of_profiles_that_are_gone() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("gcs-secrets.json"),
        r#"{"secret://rtk/00000000-0000-4000-8000-000000000000": {"value": "left over"},
            "secret://vworld/key": {"value": "kept"}}"#,
    )
    .unwrap();
    let server = open(dir).await;
    let secrets = std::fs::read_to_string(server.secrets()).unwrap();
    assert!(!secrets.contains("left over"), "{secrets}");
    assert!(secrets.contains("kept"), "{secrets}");
}

#[tokio::test]
async fn releasing_a_deleted_vehicle_drops_only_its_site() {
    let server = server().await;
    let (_, pier) = server
        .admin("POST", "/site-profiles", Some(json!({ "name": "Pier" })))
        .await;
    let pier_id = pier["id"].as_str().unwrap().to_owned();
    for sysid in [3, 7] {
        server
            .admin(
                "PUT",
                &format!("/vehicles/{sysid}/site-profile"),
                Some(json!({ "site_profile": pier_id })),
            )
            .await;
    }
    let release = |sysid: u8| {
        server.store.write(Durability::Normal, move |tx| {
            let sysid = ops_api::Sysid::new(sysid).unwrap();
            Ok::<_, StoreError>(fleet_config::release_vehicle(tx, sysid)?)
        })
    };
    let released = release(3).await.unwrap();
    assert_eq!(
        released.as_ref().map(fleet_config::SiteProfileId::as_str),
        Some(pier_id.as_str())
    );
    assert_eq!(
        release(3).await.unwrap(),
        None,
        "a vehicle at no site releases nothing"
    );
    let (_, read) = server
        .admin("GET", &format!("/site-profiles/{pier_id}"), None)
        .await;
    assert_eq!(read["vehicles"], json!([7]));
}
