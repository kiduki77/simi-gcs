mod common;

use std::time::{Duration, Instant};

use accounts::{LocalResetError, Me};
use axum::http::StatusCode;
use serde_json::json;
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes};

use common::{HOME, Reply, TestServer, call, create_first_admin, login, server};

const PASSWORD: &str = "correct horse battery";
const NEW_PASSWORD: &str = "a brand new password";

#[utoipa::path(get, path = "/ping")]
async fn ping() -> &'static str {
    "pong"
}

/// A server with an admin and an operator `pilot`, plus `GET
/// /api/test/v1/ping` for any operator. Returns the admin's cookie and the
/// pilot's id.
async fn with_pilot(resync_every: Duration) -> (TestServer, String, i64) {
    let spec = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Forbidden,
    };
    let server = server(
        resync_every,
        Routes::new().route(simi_http::handler!(ping), spec),
    )
    .await;
    let router = &server.router;
    let admin = create_first_admin(router, "admin", PASSWORD)
        .await
        .session_cookie();
    let form =
        json!({ "username": "pilot", "password": PASSWORD, "name": "Kim Pilot", "contact": "010" });
    call(
        router,
        "POST",
        "/api/auth/v1/signup",
        HOME,
        None,
        Some(form),
    )
    .await;
    let directory: accounts::UserDirectory = call(
        router,
        "GET",
        "/api/auth/v1/users",
        HOME,
        Some(&admin),
        None,
    )
    .await
    .json();
    let approve = format!(
        "/api/auth/v1/signup-requests/{}/approve",
        directory.signup_requests[0].id
    );
    let pilot: accounts::User = call(router, "POST", &approve, HOME, Some(&admin), None)
        .await
        .json();
    (server, admin, pilot.id)
}

async fn admin_reset(server: &TestServer, admin: &str, id: i64, password: &str) {
    let reply = call(
        &server.router,
        "POST",
        &format!("/api/auth/v1/users/{id}/reset-password"),
        HOME,
        Some(admin),
        Some(json!({ "password": password })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
}

async fn change(server: &TestServer, cookie: &str, current: &str, new: &str) -> Reply {
    call(
        &server.router,
        "POST",
        "/api/auth/v1/me/password",
        HOME,
        Some(cookie),
        Some(json!({ "current_password": current, "new_password": new })),
    )
    .await
}

async fn get(server: &TestServer, path: &str, cookie: &str) -> Reply {
    call(&server.router, "GET", path, HOME, Some(cookie), None).await
}

#[tokio::test]
async fn forced_change_blocks_api() {
    let (server, admin, pilot) = with_pilot(accounts::RESYNC_EVERY).await;
    admin_reset(&server, &admin, pilot, "temporary pass").await;
    let reply = login(&server.router, HOME, "pilot", "temporary pass").await;
    assert!(reply.json::<Me>().must_change);
    let cookie = reply.session_cookie();

    let blocked = get(&server, "/api/test/v1/ping", &cookie).await;
    assert_eq!(blocked.status, StatusCode::FORBIDDEN);
    assert_eq!(blocked.envelope().code, "password_change_required");
    let me = get(&server, "/api/auth/v1/me", &cookie).await;
    assert_eq!(me.status, StatusCode::OK);
    assert!(me.json::<Me>().must_change);

    for (current, new, code) in [
        ("wrong password", NEW_PASSWORD, "current_password_incorrect"),
        ("temporary pass", "temporary pass", "password_unchanged"),
        ("temporary pass", "short", "weak_password"),
    ] {
        let refused = change(&server, &cookie, current, new).await;
        assert_eq!(refused.envelope().code, code, "{current} -> {new}");
        let still = get(&server, "/api/test/v1/ping", &cookie).await;
        assert_eq!(still.envelope().code, "password_change_required");
    }

    let changed = change(&server, &cookie, "temporary pass", NEW_PASSWORD).await;
    assert_eq!(changed.status, StatusCode::OK);
    assert!(!changed.json::<Me>().must_change);
    let open = get(&server, "/api/test/v1/ping", &cookie).await;
    assert_eq!(open.status, StatusCode::OK, "the same session goes on");
    assert!(
        !get(&server, "/api/auth/v1/me", &cookie)
            .await
            .json::<Me>()
            .must_change
    );
    let relogin = login(&server.router, HOME, "pilot", NEW_PASSWORD).await;
    assert!(!relogin.json::<Me>().must_change);
}

#[tokio::test]
async fn a_user_who_must_change_their_password_can_still_log_out() {
    let (server, admin, pilot) = with_pilot(accounts::RESYNC_EVERY).await;
    admin_reset(&server, &admin, pilot, "temporary pass").await;
    let cookie = login(&server.router, HOME, "pilot", "temporary pass")
        .await
        .session_cookie();
    let out = call(
        &server.router,
        "POST",
        "/api/auth/v1/logout",
        HOME,
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(out.status, StatusCode::NO_CONTENT);
    let me = get(&server, "/api/auth/v1/me", &cookie).await;
    assert_eq!(me.envelope().code, "session_expired");
}

#[tokio::test]
async fn changing_the_password_ends_only_the_other_sessions() {
    let (server, _, _) = with_pilot(accounts::RESYNC_EVERY).await;
    let laptop = login(&server.router, HOME, "pilot", PASSWORD)
        .await
        .session_cookie();
    let tablet = login(&server.router, "10.0.0.8:1", "pilot", PASSWORD)
        .await
        .session_cookie();
    let changed = change(&server, &laptop, PASSWORD, NEW_PASSWORD).await;
    assert_eq!(changed.status, StatusCode::OK);

    let ended = get(&server, "/api/auth/v1/me", &tablet).await;
    assert_eq!(ended.envelope().code, "session_expired");
    assert_eq!(
        get(&server, "/api/test/v1/ping", &laptop).await.status,
        StatusCode::OK
    );
    let old = login(&server.router, HOME, "pilot", PASSWORD).await;
    assert_eq!(old.envelope().code, "invalid_credentials");
    assert_eq!(
        login(&server.router, HOME, "pilot", NEW_PASSWORD)
            .await
            .status,
        StatusCode::OK
    );

    let rows: Vec<(String, String)> = server
        .cli()
        .prepare("SELECT actor, result FROM audit_events WHERE kind = 'accounts.password_change'")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, [("user:pilot".to_owned(), "accepted".to_owned())]);
}

#[tokio::test]
async fn wrong_current_passwords_count_toward_the_login_limit() {
    let (server, _, _) = with_pilot(accounts::RESYNC_EVERY).await;
    let cookie = login(&server.router, HOME, "pilot", PASSWORD)
        .await
        .session_cookie();
    for _ in 0..6 {
        let wrong = change(&server, &cookie, "not my password", NEW_PASSWORD).await;
        assert_eq!(wrong.envelope().code, "current_password_incorrect");
    }
    let locked = change(&server, &cookie, PASSWORD, NEW_PASSWORD).await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(locked.envelope().code, "locked");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_reset_while_the_server_runs_forces_a_change_and_ends_sessions() {
    let resync = Duration::from_millis(200);
    let (server, admin, _) = with_pilot(resync).await;
    let pilot = login(&server.router, HOME, "pilot", PASSWORD)
        .await
        .session_cookie();

    let temporary = accounts::reset_password_locally(&server.db, "Pilot").unwrap();

    let deadline = Instant::now() + resync * 20;
    loop {
        let me = get(&server, "/api/auth/v1/me", &pilot).await;
        if me.status == StatusCode::UNAUTHORIZED {
            assert_eq!(me.envelope().code, "session_expired");
            break;
        }
        assert!(Instant::now() < deadline, "the session outlived the resync");
        tokio::time::sleep(resync / 4).await;
    }
    assert_eq!(
        get(&server, "/api/auth/v1/me", &admin).await.status,
        StatusCode::OK,
        "other accounts keep their sessions"
    );
    let old = login(&server.router, HOME, "pilot", PASSWORD).await;
    assert_eq!(old.envelope().code, "invalid_credentials");
    let new = login(&server.router, HOME, "pilot", &temporary).await;
    assert!(new.json::<Me>().must_change);
    let blocked = get(&server, "/api/test/v1/ping", &new.session_cookie()).await;
    assert_eq!(blocked.envelope().code, "password_change_required");

    let audit: (String, String, String) = server
        .cli()
        .query_row(
            "SELECT actor, target, params_json FROM audit_events
             WHERE kind = 'accounts.cli_password_reset'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let params: serde_json::Value = serde_json::from_str(&audit.2).unwrap();
    assert_eq!(audit.0, simi_http::LOCAL_ACTOR);
    assert!(audit.1.starts_with("users/"));
    assert_eq!(params, json!({ "username": "pilot", "role": "operator" }));
    assert!(
        !audit.2.contains(&temporary),
        "the password is not recorded"
    );
}

#[tokio::test]
async fn a_local_reset_refuses_unknown_accounts_and_missing_databases() {
    let (server, _, _) = with_pilot(accounts::RESYNC_EVERY).await;
    assert!(matches!(
        accounts::reset_password_locally(&server.db, "nobody"),
        Err(LocalResetError::UnknownUser(name)) if name == "nobody"
    ));
    let missing = server.db.with_file_name("elsewhere.db");
    assert!(matches!(
        accounts::reset_password_locally(&missing, "pilot"),
        Err(LocalResetError::NoDatabase(_))
    ));
    assert!(!missing.exists(), "the CLI never creates a database");
}
