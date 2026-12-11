//! G3-08 acceptance tests (frozen). Notification preferences under
//! `/api/auth/v1/me/preferences`: one switch pair per notice kind and two
//! sound switches, patched per leaf.

mod common;

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use simi_http::Routes;

use common::{HOME, Reply, TestServer, call, create_first_admin, login, server};

const PASSWORD: &str = "correct horse battery";
const PREFS: &str = "/api/auth/v1/me/preferences";
const PILOT_PC: &str = "10.0.0.31:40000";
const OTHER_PC: &str = "10.0.0.32:40000";

struct World {
    server: TestServer,
    pilot: String,
    pilot_id: i64,
}

async fn logged_in(router: &Router, from: &str, username: &str) -> String {
    let reply = login(router, from, username, PASSWORD).await;
    assert_eq!(reply.status, StatusCode::OK, "{username} logs in");
    reply.session_cookie()
}

/// An admin, and an operator `pilot` logged in from [`PILOT_PC`].
async fn world() -> World {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let first = create_first_admin(&server.router, "admin", PASSWORD).await;
    assert_eq!(first.status, StatusCode::CREATED);
    let admin = first.session_cookie();
    let form = json!({
        "username": "pilot",
        "password": PASSWORD,
        "name": "Kim Pilot",
        "contact": "010-0000-0000",
    });
    let signup = call(
        &server.router,
        "POST",
        "/api/auth/v1/signup",
        "10.0.0.50:1",
        None,
        Some(form),
    )
    .await;
    assert_eq!(signup.status, StatusCode::CREATED);
    let directory = call(
        &server.router,
        "GET",
        "/api/auth/v1/users",
        HOME,
        Some(&admin),
        None,
    )
    .await;
    let request = directory.json::<Value>()["signup_requests"][0]["id"]
        .as_i64()
        .unwrap();
    let approved = call(
        &server.router,
        "POST",
        &format!("/api/auth/v1/signup-requests/{request}/approve"),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(approved.status, StatusCode::CREATED);
    let pilot_id = approved.json::<Value>()["id"].as_i64().unwrap();
    let pilot = logged_in(&server.router, PILOT_PC, "pilot").await;
    World {
        server,
        pilot,
        pilot_id,
    }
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

async fn prefs(server: &TestServer, cookie: &str) -> Value {
    let reply = call(&server.router, "GET", PREFS, HOME, Some(cookie), None).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    reply.json()
}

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

#[tokio::test]
async fn notification_preferences_partial_patch() {
    let World { server, pilot, .. } = world().await;
    let before = prefs(&server, &pilot).await;
    assert_eq!(
        before["notifications"],
        default_notifications(),
        "every kind and both sounds are always present"
    );

    let mut expected = before.clone();
    expected["notifications"]["kinds"]["link_lost"]["toast"] = json!(false);
    assert_eq!(
        saved(
            &server,
            &pilot,
            json!({ "notifications": { "kinds": { "link_lost": { "toast": false } } } }),
        )
        .await,
        expected,
        "one leaf changes and the answer is the saved whole"
    );
    assert_eq!(prefs(&server, &pilot).await, expected);

    let other_pc = logged_in(&server.router, OTHER_PC, "pilot").await;
    let (inbox, toast) = tokio::join!(
        patch(
            &server,
            &pilot,
            json!({ "notifications": { "kinds": { "geofence_breached": { "inbox": false } } } }),
        ),
        patch(
            &server,
            &other_pc,
            json!({ "notifications": { "kinds": { "records_dropped": { "toast": false } } } }),
        ),
    );
    assert_eq!(inbox.status, StatusCode::OK);
    assert_eq!(toast.status, StatusCode::OK);
    expected["notifications"]["kinds"]["geofence_breached"]["inbox"] = json!(false);
    expected["notifications"]["kinds"]["records_dropped"]["toast"] = json!(false);
    assert_eq!(
        prefs(&server, &pilot).await,
        expected,
        "neither concurrent PATCH overwrote the other's leaf"
    );

    server.settle_writes().await;
    let changed: Vec<Value> = server
        .cli()
        .prepare(
            "SELECT params_json FROM audit_events
             WHERE kind = 'accounts.preferences' AND result = 'accepted' ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|params| {
            let params: Value = serde_json::from_str(&params.unwrap()).unwrap();
            params["outcome"]["changed"].clone()
        })
        .collect();
    assert_eq!(
        changed,
        vec![json!(["notifications"]); 3],
        "the audit names the field, never the leaf values"
    );
}

#[tokio::test]
async fn invalid_notification_preferences() {
    let World { server, pilot, .. } = world().await;
    let before = saved(
        &server,
        &pilot,
        json!({ "notifications": { "sound": { "warning": true } } }),
    )
    .await;

    let bad = [
        json!({ "notifications": { "kinds": { "armed_changed": { "toast": false } } } }),
        json!({ "notifications": { "kinds": { "link_lost": { "sound": false } } } }),
        json!({ "notifications": { "kinds": { "link_lost": { "toast": "no" } } } }),
        json!({ "notifications": { "kinds": { "link_lost": { "toast": null } } } }),
        json!({ "notifications": null }),
        json!({ "notifications": { "kinds": { "link_lost": [false] } } }),
        json!({ "language": "en", "notifications": { "sound": { "info": true } } }),
    ];
    for body in bad {
        let reply = patch(&server, &pilot, body.clone()).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}: {}",
            String::from_utf8_lossy(&reply.body)
        );
        let envelope = reply.envelope();
        assert_eq!(envelope.code, "invalid_preferences", "{body}");
        assert_eq!(
            Value::Object(envelope.params)["errors"],
            json!([{ "field": "notifications", "code": "invalid_value" }]),
            "{body}"
        );
        assert_eq!(prefs(&server, &pilot).await, before, "{body} saved nothing");
    }
}

#[tokio::test]
async fn stored_notification_preferences_fall_back_per_leaf() {
    let World {
        server,
        pilot,
        pilot_id,
    } = world().await;
    let stored = json!({
        "theme": "light",
        "notifications": {
            "kinds": {
                "link_lost": { "inbox": false, "toast": false },
                "armed_changed": { "inbox": false, "toast": false },
                "geofence_breached": { "inbox": "no", "toast": false },
            },
            "sound": { "critical": false, "warning": true },
        },
    });
    server
        .cli()
        .execute(
            "INSERT INTO user_preferences (user_id, prefs_json) VALUES (?1, ?2)",
            (pilot_id, stored.to_string()),
        )
        .unwrap();

    let mut expected = default_notifications();
    expected["kinds"]["link_lost"] = json!({ "inbox": false, "toast": false });
    expected["kinds"]["geofence_breached"] = json!({ "inbox": true, "toast": false });
    expected["sound"] = json!({ "critical": false, "warning": true });
    let read = prefs(&server, &pilot).await;
    assert_eq!(
        read["notifications"], expected,
        "an unknown kind drops, a bad leaf and a missing kind default, the rest is kept"
    );
    assert_eq!(read["theme"], "light", "the other fields are kept");
}
