mod common;

use std::net::SocketAddr;

use accounts::service_token::{NewServiceToken, TokenScope};
use accounts::{AuthError, Me, User, UserDirectory};
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use simi_http::{Actor, DomainError, Role, Routes};
use tower::ServiceExt;

use common::{HOME, HOST, Reply, TestServer, call, create_first_admin, login, server};

const PASSWORD: &str = "correct horse battery";
const PREFS: &str = "/api/auth/v1/me/preferences";
const PILOT_PC: &str = "10.0.0.31:40000";
const OTHER_PC: &str = "10.0.0.32:40000";
const PEER: &str = "6c1a8f0e2b3d4c5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6";

struct World {
    server: TestServer,
    admin: String,
    admin_id: i64,
    pilot: String,
    pilot_id: i64,
}

async fn directory(router: &Router, admin: &str) -> UserDirectory {
    let reply = call(router, "GET", "/api/auth/v1/users", HOME, Some(admin), None).await;
    assert_eq!(reply.status, StatusCode::OK);
    reply.json()
}

/// Signs `username` up from `from` and approves the request.
async fn approved(router: &Router, admin: &str, username: &str, from: &str) -> User {
    let form = json!({
        "username": username,
        "password": PASSWORD,
        "name": "Kim Pilot",
        "contact": "010-0000-0000",
    });
    let signup = call(
        router,
        "POST",
        "/api/auth/v1/signup",
        from,
        None,
        Some(form),
    )
    .await;
    assert_eq!(signup.status, StatusCode::CREATED);
    let request = directory(router, admin)
        .await
        .signup_requests
        .into_iter()
        .find(|r| r.username == username)
        .expect("the request is listed");
    let reply = call(
        router,
        "POST",
        &format!("/api/auth/v1/signup-requests/{}/approve", request.id),
        HOME,
        Some(admin),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    reply.json()
}

async fn logged_in(router: &Router, from: &str, username: &str, password: &str) -> String {
    let reply = login(router, from, username, password).await;
    assert_eq!(reply.status, StatusCode::OK, "{username} logs in");
    reply.session_cookie()
}

/// An admin and an operator `pilot` logged in from [`PILOT_PC`].
async fn world() -> World {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let first = create_first_admin(&server.router, "admin", PASSWORD).await;
    assert_eq!(first.status, StatusCode::CREATED);
    let admin = first.session_cookie();
    let admin_id = first.json::<Me>().id;
    let pilot_id = approved(&server.router, &admin, "pilot", "10.0.0.50:1")
        .await
        .id;
    let pilot = logged_in(&server.router, PILOT_PC, "pilot", PASSWORD).await;
    World {
        server,
        admin,
        admin_id,
        pilot,
        pilot_id,
    }
}

async fn get(server: &TestServer, cookie: &str) -> Reply {
    call(&server.router, "GET", PREFS, HOME, Some(cookie), None).await
}

async fn patch(server: &TestServer, cookie: &str, body: Value) -> Reply {
    call(
        &server.router,
        "PATCH",
        PREFS,
        HOME,
        Some(cookie),
        Some(body),
    )
    .await
}

/// The caller's preferences, which must be readable.
async fn prefs(server: &TestServer, cookie: &str) -> Value {
    let reply = get(server, cookie).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    reply.json()
}

/// A PATCH that must succeed; returns the saved whole.
async fn saved(server: &TestServer, cookie: &str, body: Value) -> Value {
    let reply = patch(server, cookie, body.clone()).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "{body}: {}",
        String::from_utf8_lossy(&reply.body)
    );
    reply.json()
}

fn default_notifications() -> Value {
    let on = json!({ "inbox": true, "toast": true });
    json!({
        "kinds": {
            "link_lost": on,
            "geofence_breached": on,
            "signup_requested": on,
            "archive_problems_found": on,
            "video_server_restarted": on,
            "records_dropped": on,
        },
        "sound": { "critical": true, "warning": false },
    })
}

fn defaults() -> Value {
    json!({
        "language": "ko",
        "theme": "dark",
        "basemap": "base",
        "start_location": null,
        "notifications": default_notifications(),
        "external_image_consent": false,
    })
}

fn assert_refused(reply: &Reply, status: StatusCode, code: &str, context: &str) {
    assert_eq!(
        reply.status,
        status,
        "{context}: {}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(reply.envelope().code, code, "{context}");
}

fn field_errors(reply: &Reply, context: &str) -> Value {
    assert_refused(
        reply,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_preferences",
        context,
    );
    Value::Object(reply.envelope().params)["errors"].clone()
}

fn stored_row(server: &TestServer, user_id: i64) -> Option<String> {
    use simi_store::rusqlite::OptionalExtension;
    server
        .cli()
        .query_row(
            "SELECT prefs_json FROM user_preferences WHERE user_id = ?1",
            [user_id],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

/// `(lat, lon)` of a preferences body, or `None` when `start_location` is
/// null.
fn location(body: &Value) -> Option<(f64, f64)> {
    let location = &body["start_location"];
    if location.is_null() {
        return None;
    }
    Some((
        location["lat"].as_f64().expect("lat is a number"),
        location["lon"].as_f64().expect("lon is a number"),
    ))
}

async fn with_bearer(
    server: &TestServer,
    method: &str,
    bearer: &str,
    body: Option<Value>,
) -> Reply {
    let request = Request::builder()
        .method(method)
        .uri(PREFS)
        .header(header::HOST, HOST)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .extension(ConnectInfo(HOME.parse::<SocketAddr>().unwrap()));
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = server.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

#[tokio::test]
async fn preferences_partial_patch() {
    let World { server, pilot, .. } = world().await;
    let full = json!({
        "language": "en",
        "theme": "light",
        "basemap": "satellite",
        "start_location": { "lat": 37.5, "lon": 127.0 },
        "notifications": default_notifications(),
        "external_image_consent": true,
    });
    assert_eq!(saved(&server, &pilot, full.clone()).await, full);

    let expected = json!({
        "language": "ko",
        "theme": "light",
        "basemap": "satellite",
        "start_location": { "lat": 37.5, "lon": 127.0 },
        "notifications": default_notifications(),
        "external_image_consent": true,
    });
    assert_eq!(
        saved(&server, &pilot, json!({ "language": "ko" })).await,
        expected,
        "only the named field changes and the answer is the saved whole"
    );
    assert_eq!(prefs(&server, &pilot).await, expected);
}

#[tokio::test]
async fn preferences_default_without_a_row() {
    let World {
        server,
        pilot,
        pilot_id,
        ..
    } = world().await;
    assert_eq!(stored_row(&server, pilot_id), None);
    assert_eq!(prefs(&server, &pilot).await, defaults());
}

#[tokio::test]
async fn preferences_follow_the_account() {
    let World { server, pilot, .. } = world().await;
    saved(&server, &pilot, json!({ "language": "en" })).await;

    let other_pc = logged_in(&server.router, OTHER_PC, "pilot", PASSWORD).await;
    assert_eq!(
        prefs(&server, &other_pc).await["language"],
        "en",
        "another PC sees the language at once"
    );

    let server = server.restart().await;
    let after_restart = logged_in(&server.router, OTHER_PC, "pilot", PASSWORD).await;
    assert_eq!(
        prefs(&server, &after_restart).await["language"],
        "en",
        "the language survives a restart"
    );
}

#[tokio::test]
async fn preferences_are_per_user() {
    let World {
        server,
        admin,
        admin_id,
        pilot,
        ..
    } = world().await;
    saved(
        &server,
        &pilot,
        json!({ "language": "en", "theme": "light" }),
    )
    .await;
    assert_eq!(
        prefs(&server, &admin).await,
        defaults(),
        "the pilot's change is not the admin's"
    );
    let mine = prefs(&server, &pilot).await;
    assert_eq!(
        (&mine["language"], &mine["theme"]),
        (&json!("en"), &json!("light"))
    );

    let aimed = patch(
        &server,
        &pilot,
        json!({ "user_id": admin_id, "language": "en" }),
    )
    .await;
    assert_refused(
        &aimed,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_error",
        "a body cannot name a user",
    );
    assert_eq!(prefs(&server, &admin).await, defaults());
}

#[tokio::test]
async fn concurrent_patches_keep_both_fields() {
    let World { server, pilot, .. } = world().await;
    let other_pc = logged_in(&server.router, OTHER_PC, "pilot", PASSWORD).await;
    let (language, theme) = tokio::join!(
        patch(&server, &pilot, json!({ "language": "en" })),
        patch(&server, &other_pc, json!({ "theme": "light" })),
    );
    assert_eq!(language.status, StatusCode::OK);
    assert_eq!(theme.status, StatusCode::OK);
    let both = prefs(&server, &pilot).await;
    assert_eq!(
        (&both["language"], &both["theme"]),
        (&json!("en"), &json!("light")),
        "neither PATCH overwrote the other's field"
    );
}

#[tokio::test]
async fn invalid_fields_all_reported_nothing_saved() {
    let World { server, pilot, .. } = world().await;
    let before = saved(&server, &pilot, json!({ "theme": "light" })).await;

    let reply = patch(
        &server,
        &pilot,
        json!({
            "language": "fr",
            "theme": "blue",
            "basemap": null,
            "start_location": { "lat": 91, "lon": 0 },
        }),
    )
    .await;
    assert_eq!(
        field_errors(&reply, "every bad field"),
        json!([
            { "field": "language", "code": "invalid_value" },
            { "field": "theme", "code": "invalid_value" },
            { "field": "basemap", "code": "invalid_value" },
            { "field": "start_location", "code": "out_of_range" },
        ])
    );
    assert_eq!(prefs(&server, &pilot).await, before, "nothing was saved");

    let mixed = patch(
        &server,
        &pilot,
        json!({ "language": "en", "theme": "blue" }),
    )
    .await;
    assert_eq!(
        field_errors(&mixed, "one good field and one bad"),
        json!([{ "field": "theme", "code": "invalid_value" }])
    );
    assert_eq!(
        prefs(&server, &pilot).await,
        before,
        "the good field is not saved either"
    );
}

#[tokio::test]
async fn start_location_shape_and_bounds() {
    let World { server, pilot, .. } = world().await;
    let invalid = json!([{ "field": "start_location", "code": "invalid_value" }]);
    let out_of_range = json!([{ "field": "start_location", "code": "out_of_range" }]);

    for (body, expected) in [
        (json!({ "start_location": { "lat": 37.5 } }), &invalid),
        (
            json!({ "start_location": { "lat": 1, "lon": 2, "zoom": 3 } }),
            &invalid,
        ),
        (
            json!({ "start_location": { "lat": 0, "lon": 180.5 } }),
            &out_of_range,
        ),
        (
            json!({ "start_location": { "lat": -90.5, "lon": 0 } }),
            &out_of_range,
        ),
    ] {
        let reply = patch(&server, &pilot, body.clone()).await;
        assert_eq!(&field_errors(&reply, &body.to_string()), expected, "{body}");
        assert_eq!(location(&prefs(&server, &pilot).await), None, "{body}");
    }

    let south_east = saved(
        &server,
        &pilot,
        json!({ "start_location": { "lat": -90, "lon": 180 } }),
    )
    .await;
    assert_eq!(
        location(&south_east),
        Some((-90.0, 180.0)),
        "bounds are inclusive"
    );
    let north_west = saved(
        &server,
        &pilot,
        json!({ "start_location": { "lat": 90, "lon": -180 } }),
    )
    .await;
    assert_eq!(
        location(&north_west),
        Some((90.0, -180.0)),
        "bounds are inclusive"
    );

    saved(&server, &pilot, json!({})).await;
    assert_eq!(
        location(&prefs(&server, &pilot).await),
        Some((90.0, -180.0)),
        "an absent start_location keeps the saved one"
    );

    let cleared = saved(&server, &pilot, json!({ "start_location": null })).await;
    assert_eq!(location(&cleared), None);
    assert_eq!(
        prefs(&server, &pilot).await["start_location"],
        Value::Null,
        "null clears the start location"
    );
}

#[tokio::test]
async fn unknown_keys_are_refused() {
    let World {
        server,
        pilot,
        pilot_id,
        ..
    } = world().await;
    for body in [
        json!({ "domain": "default-gcs" }),
        json!([]),
        json!(["ko"]),
        json!("ko"),
        json!(42),
        Value::Null,
    ] {
        let reply = patch(&server, &pilot, body.clone()).await;
        assert_refused(
            &reply,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
            &body.to_string(),
        );
    }
    assert_eq!(stored_row(&server, pilot_id), None, "nothing was saved");

    saved(&server, &pilot, json!({ "language": "en" })).await;
    let reply = patch(
        &server,
        &pilot,
        json!({ "language": "ko", "domain": "default-gcs" }),
    )
    .await;
    assert_refused(
        &reply,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_error",
        "a valid field beside an unknown key",
    );
    assert_eq!(prefs(&server, &pilot).await["language"], "en");
}

#[tokio::test]
async fn preferences_need_a_user() {
    let World {
        server,
        admin_id,
        pilot_id,
        ..
    } = world().await;
    let anonymous_get = call(&server.router, "GET", PREFS, HOME, None, None).await;
    assert_refused(
        &anonymous_get,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "GET without a cookie",
    );
    let anonymous_patch = call(
        &server.router,
        "PATCH",
        PREFS,
        HOME,
        None,
        Some(json!({ "language": "en" })),
    )
    .await;
    assert_refused(
        &anonymous_patch,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "PATCH without a cookie",
    );

    let issuer = Actor::User {
        id: admin_id,
        username: "admin".to_owned(),
        role: Role::Admin,
    };
    let issued = server
        .accounts
        .issue_service_token(
            &issuer,
            NewServiceToken {
                name: "studio-a".to_owned(),
                scope: TokenScope::SimAttach,
                peer_fingerprint: PEER.to_owned(),
                studio_addr: None,
            },
        )
        .await
        .unwrap();
    let token = issued.secret.expose().to_owned();
    let token_get = with_bearer(&server, "GET", &token, None).await;
    assert_refused(
        &token_get,
        StatusCode::FORBIDDEN,
        "forbidden",
        "GET with a service token",
    );
    let token_patch =
        with_bearer(&server, "PATCH", &token, Some(json!({ "language": "en" }))).await;
    assert_refused(
        &token_patch,
        StatusCode::FORBIDDEN,
        "forbidden",
        "PATCH with a service token",
    );

    for id in [admin_id, pilot_id] {
        assert_eq!(stored_row(&server, id), None, "nothing was saved for {id}");
    }
}

#[tokio::test]
async fn must_change_cannot_use_preferences() {
    let World {
        server,
        admin,
        pilot_id,
        ..
    } = world().await;
    let reset = call(
        &server.router,
        "POST",
        &format!("/api/auth/v1/users/{pilot_id}/reset-password"),
        HOME,
        Some(&admin),
        Some(json!({ "password": "temporary pass" })),
    )
    .await;
    assert_eq!(reset.status, StatusCode::NO_CONTENT);
    let relogin = login(&server.router, PILOT_PC, "pilot", "temporary pass").await;
    assert!(relogin.json::<Me>().must_change);
    let cookie = relogin.session_cookie();

    assert_refused(
        &get(&server, &cookie).await,
        StatusCode::FORBIDDEN,
        "password_change_required",
        "GET while a password change is required",
    );
    assert_refused(
        &patch(&server, &cookie, json!({ "language": "en" })).await,
        StatusCode::FORBIDDEN,
        "password_change_required",
        "PATCH while a password change is required",
    );
    assert_eq!(stored_row(&server, pilot_id), None);
}

#[tokio::test]
async fn deleted_users_preferences_go_with_the_account() {
    let World {
        server,
        admin,
        pilot,
        pilot_id,
        ..
    } = world().await;
    saved(
        &server,
        &pilot,
        json!({ "language": "en", "start_location": { "lat": 37.5, "lon": 127.0 } }),
    )
    .await;
    assert!(stored_row(&server, pilot_id).is_some());

    let delete = call(
        &server.router,
        "DELETE",
        &format!("/api/auth/v1/users/{pilot_id}"),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT);
    assert_eq!(
        stored_row(&server, pilot_id),
        None,
        "the row goes with the user"
    );

    let successor = approved(&server.router, &admin, "copilot", "10.0.0.51:1").await;
    assert_eq!(
        successor.id, pilot_id,
        "precondition: the new account reuses the deleted id"
    );
    let cookie = logged_in(&server.router, OTHER_PC, "copilot", PASSWORD).await;
    assert_eq!(prefs(&server, &cookie).await, defaults());
}

#[tokio::test]
async fn storage_failure_is_not_defaults() {
    let World { server, pilot, .. } = world().await;
    saved(&server, &pilot, json!({ "theme": "light" })).await;
    server
        .cli()
        .execute_batch("DROP TABLE user_preferences")
        .unwrap();

    assert_refused(
        &get(&server, &pilot).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "storage_unavailable",
        "GET with the table gone",
    );
    assert_refused(
        &patch(&server, &pilot, json!({ "language": "en" })).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "storage_unavailable",
        "PATCH with the table gone",
    );
}

#[tokio::test]
async fn stored_fields_fall_back_one_by_one() {
    let World {
        server,
        pilot,
        pilot_id,
        ..
    } = world().await;
    let insert = |prefs_json: &str| {
        server.cli().execute(
            "INSERT INTO user_preferences (user_id, prefs_json) VALUES (?1, ?2)",
            (pilot_id, prefs_json),
        )
    };
    assert!(insert("not json").is_err(), "a row must be JSON");
    assert!(insert(r#"["ko"]"#).is_err(), "a row must be a JSON object");
    assert_eq!(stored_row(&server, pilot_id), None);

    insert(r#"{"language":"ja","theme":"light"}"#).unwrap();
    assert_eq!(
        prefs(&server, &pilot).await,
        json!({
            "language": "ko",
            "theme": "light",
            "basemap": "base",
            "start_location": null,
            "notifications": default_notifications(),
            "external_image_consent": false,
        }),
        "the unreadable language falls back alone; the theme is kept"
    );
}

#[tokio::test]
async fn preference_writes_are_audited() {
    let World { server, pilot, .. } = world().await;
    saved(&server, &pilot, json!({ "language": "ko" })).await;
    let refused = patch(
        &server,
        &pilot,
        json!({
            "language": "fr",
            "theme": "blue",
            "basemap": null,
            "start_location": { "lat": 91, "lon": 0 },
        }),
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    server.settle_writes().await;

    let rows: Vec<(String, String, String, String)> = server
        .cli()
        .prepare(
            "SELECT actor, target, result, params_json FROM audit_events
             WHERE kind = 'accounts.preferences' ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (actor, target, _, _) in &rows {
        assert_eq!(actor, "user:pilot");
        assert_eq!(target, PREFS);
    }

    let (_, _, accepted, accepted_params) = &rows[0];
    assert_eq!(accepted, "accepted");
    let accepted_params: Value = serde_json::from_str(accepted_params).unwrap();
    assert_eq!(
        accepted_params["outcome"]["changed"],
        json!(["language"]),
        "the fields the body named, even when the value was already set"
    );

    let (_, _, rejected, rejected_params) = &rows[1];
    assert_eq!(rejected, "rejected");
    let rejected_params: Value = serde_json::from_str(rejected_params).unwrap();
    assert!(
        rejected_params.get("outcome").is_none(),
        "a refused PATCH has no outcome: {rejected_params}"
    );

    for (_, _, _, params) in &rows {
        for value in [r#""ko""#, r#""fr""#, r#""blue""#, "91"] {
            assert!(!params.contains(value), "{params} holds the value {value}");
        }
    }
}

/// G7-07 C6. Consent to send a map image to an external provider is off until the caller turns
/// it on, and turning it on is an audited preference write that names the field.
#[tokio::test]
async fn external_image_consent_defaults_off() {
    let World {
        server,
        pilot,
        pilot_id,
        ..
    } = world().await;
    assert_eq!(stored_row(&server, pilot_id), None);
    assert_eq!(
        prefs(&server, &pilot).await["external_image_consent"],
        false
    );

    let saved = saved(&server, &pilot, json!({ "external_image_consent": true })).await;
    assert_eq!(saved["external_image_consent"], true, "{saved}");
    assert_eq!(prefs(&server, &pilot).await["external_image_consent"], true);
    server.settle_writes().await;

    let params: Vec<String> = server
        .cli()
        .prepare(
            "SELECT params_json FROM audit_events
             WHERE kind = 'accounts.preferences' AND result = 'accepted' ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(params.len(), 1, "{params:?}");
    let params: Value = serde_json::from_str(&params[0]).unwrap();
    assert_eq!(
        params["outcome"]["changed"],
        json!(["external_image_consent"]),
        "{params}"
    );
}

#[test]
fn preference_situations_are_claimed() {
    let claimed = AuthError::situations();
    for situation in [
        "auth_invalid_language",
        "auth_invalid_theme",
        "auth_invalid_start_location",
        "auth_invalid_domain",
    ] {
        assert!(claimed.contains(&situation), "{situation} is not claimed");
    }
}

#[tokio::test]
async fn patch_for_a_deleted_account_writes_nothing() {
    let World {
        server,
        admin,
        pilot,
        pilot_id,
        ..
    } = world().await;
    let delete = call(
        &server.router,
        "DELETE",
        &format!("/api/auth/v1/users/{pilot_id}"),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT);

    assert_refused(
        &patch(&server, &pilot, json!({ "language": "en" })).await,
        StatusCode::UNAUTHORIZED,
        "session_expired",
        "PATCH with the deleted account's cookie",
    );
    assert_eq!(stored_row(&server, pilot_id), None);
}

fn openapi() -> Value {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../web/packages/api-auth/openapi.json"
    ))
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn schema<'a>(doc: &'a Value, name: &str) -> &'a Value {
    let schema = &doc["components"]["schemas"][name];
    assert!(schema.is_object(), "{name} is in components.schemas");
    schema
}

fn refers_to(value: &Value, name: &str) -> bool {
    let target = format!("#/components/schemas/{name}");
    match value {
        Value::Object(map) => {
            map.get("$ref").and_then(Value::as_str) == Some(target.as_str())
                || map.values().any(|inner| refers_to(inner, name))
        }
        Value::Array(items) => items.iter().any(|inner| refers_to(inner, name)),
        _ => false,
    }
}

fn nullable(value: &Value) -> bool {
    let typed_null = match &value["type"] {
        Value::String(name) => name == "null",
        Value::Array(names) => names.iter().any(|name| name == "null"),
        _ => false,
    };
    typed_null
        || value["nullable"] == Value::Bool(true)
        || ["oneOf", "anyOf"].iter().any(|key| {
            value[*key]
                .as_array()
                .is_some_and(|alternatives| alternatives.iter().any(nullable))
        })
}

fn required(schema: &Value) -> Vec<&str> {
    schema["required"]
        .as_array()
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

#[test]
fn preferences_openapi_is_typed() {
    let doc = openapi();
    let fields = [
        ("language", "UiLanguage"),
        ("theme", "UiTheme"),
        ("basemap", "PreferredBasemap"),
        ("start_location", "StartLocation"),
    ];

    let patch = schema(&doc, "UserPreferencesPatch");
    assert_eq!(patch["additionalProperties"], Value::Bool(false));
    assert!(required(patch).is_empty(), "every patch key is optional");
    let properties = patch["properties"].as_object().expect("patch properties");
    assert_eq!(properties.len(), fields.len() + 2, "{properties:?}");
    let notifications = &properties["notifications"];
    assert!(
        refers_to(notifications, "NotificationPreferencesPatch"),
        "notifications refers to its patch: {notifications}"
    );
    assert!(
        !nullable(notifications),
        "notifications is never null: {notifications}"
    );
    let consent = &properties["external_image_consent"];
    assert_eq!(consent["type"], "boolean", "{consent}");
    assert!(!nullable(consent), "consent is never null: {consent}");
    for (field, type_name) in fields {
        let property = &properties[field];
        assert!(
            refers_to(property, type_name),
            "{field} refers to {type_name}: {property}"
        );
        assert_eq!(
            nullable(property),
            field == "start_location",
            "only start_location is nullable: {field} {property}"
        );
    }

    let location = schema(&doc, "StartLocation");
    assert_eq!(location["additionalProperties"], Value::Bool(false));
    let location_required = required(location);
    assert!(location_required.contains(&"lat") && location_required.contains(&"lon"));

    let whole = schema(&doc, "UserPreferences");
    let whole_required = required(whole);
    assert!(whole_required.contains(&"external_image_consent"));
    assert_eq!(
        whole["properties"]["external_image_consent"]["type"],
        "boolean"
    );
    for (field, type_name) in fields {
        assert!(whole_required.contains(&field), "{field} is always present");
        assert!(
            refers_to(&whole["properties"][field], type_name),
            "{field} refers to {type_name}"
        );
    }

    let path = &doc["paths"][PREFS];
    assert!(
        refers_to(&path["patch"]["requestBody"], "UserPreferencesPatch"),
        "the PATCH body is the typed patch"
    );
    for method in ["get", "patch"] {
        assert!(
            refers_to(&path[method]["responses"]["200"], "UserPreferences"),
            "{method} answers the whole preferences"
        );
    }
}
