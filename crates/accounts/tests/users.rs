mod common;

use accounts::{User, UserDirectory};
use axum::Router;
use axum::http::StatusCode;
use serde_json::json;
use simi_http::Routes;

use common::{HOME, TestServer, call, create_first_admin, login, server};

const PASSWORD: &str = "correct horse battery";

async fn with_admin() -> (TestServer, String) {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let cookie = create_first_admin(&server.router, "admin", PASSWORD)
        .await
        .session_cookie();
    (server, cookie)
}

fn form(username: &str) -> serde_json::Value {
    json!({
        "username": username,
        "password": PASSWORD,
        "name": "Kim Pilot",
        "organization": "Field team",
        "contact": "010-0000-0000",
    })
}

async fn sign_up(router: &Router, from: &str, body: serde_json::Value) -> common::Reply {
    call(
        router,
        "POST",
        "/api/auth/v1/signup",
        from,
        None,
        Some(body),
    )
    .await
}

async fn directory(router: &Router, admin: &str) -> UserDirectory {
    let reply = call(router, "GET", "/api/auth/v1/users", HOME, Some(admin), None).await;
    assert_eq!(reply.status, StatusCode::OK);
    reply.json()
}

/// Signs `username` up and approves the request; returns the new user.
async fn approved(router: &Router, admin: &str, username: &str) -> User {
    assert_eq!(
        sign_up(router, "10.0.0.50:1", form(username)).await.status,
        StatusCode::CREATED
    );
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

async fn set_role(router: &Router, admin: &str, id: i64, role: &str) -> common::Reply {
    call(
        router,
        "PATCH",
        &format!("/api/auth/v1/users/{id}"),
        HOME,
        Some(admin),
        Some(json!({ "role": role })),
    )
    .await
}

#[tokio::test]
async fn signup_approve_then_login() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    assert_eq!(
        sign_up(router, "10.0.0.20:1", form("pilot")).await.status,
        StatusCode::CREATED
    );
    let listed = directory(router, &admin).await;
    assert_eq!(listed.signup_requests.len(), 1);
    let request = &listed.signup_requests[0];
    assert_eq!(
        (
            request.username.as_str(),
            request.name.as_str(),
            request.contact.as_str()
        ),
        ("pilot", "Kim Pilot", "010-0000-0000")
    );
    let waiting = login(router, "10.0.0.20:1", "pilot", PASSWORD).await;
    assert_eq!(
        waiting.envelope().code,
        "invalid_credentials",
        "no account before approval"
    );

    let path = format!("/api/auth/v1/signup-requests/{}/approve", request.id);
    let reply = call(router, "POST", &path, HOME, Some(&admin), None).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let user: User = reply.json();
    assert_eq!(user.role, accounts::AccountRole::Operator);
    assert_eq!(user.organization, "Field team");
    assert!(directory(router, &admin).await.signup_requests.is_empty());
    let me = login(router, "10.0.0.20:1", "pilot", PASSWORD).await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(
        me.json::<accounts::Me>().role,
        accounts::AccountRole::Operator
    );
}

#[tokio::test]
async fn rejected_request_is_gone_and_cannot_log_in() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    sign_up(router, "10.0.0.21:1", form("stranger")).await;
    let id = directory(router, &admin).await.signup_requests[0].id;
    let path = format!("/api/auth/v1/signup-requests/{id}/reject");
    let reply = call(router, "POST", &path, HOME, Some(&admin), None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert!(directory(router, &admin).await.signup_requests.is_empty());
    let again = call(router, "POST", &path, HOME, Some(&admin), None).await;
    assert_eq!(again.envelope().code, "signup_request_not_found");
    let login = login(router, "10.0.0.21:1", "stranger", PASSWORD).await;
    assert_eq!(login.envelope().code, "invalid_credentials");
}

#[tokio::test]
async fn signup_field_errors() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    let reply = sign_up(
        router,
        "10.0.0.22:1",
        json!({
            "username": "pi\u{200B}lot",
            "password": "short",
            "name": "  ",
            "organization": "o".repeat(101),
            "contact": "",
        }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let envelope = reply.envelope();
    assert_eq!(envelope.code, "invalid_signup");
    assert_eq!(
        serde_json::Value::Object(envelope.params),
        json!({ "errors": [
            { "field": "username", "code": "invalid_characters" },
            { "field": "password", "code": "too_short" },
            { "field": "name", "code": "required" },
            { "field": "organization", "code": "too_long" },
            { "field": "contact", "code": "required" },
        ]})
    );

    let mut no_organization = form("quiet");
    no_organization["organization"] = json!("");
    let reply = sign_up(router, "10.0.0.22:1", no_organization).await;
    assert_eq!(
        reply.status,
        StatusCode::CREATED,
        "organization may be empty"
    );

    let taken = sign_up(router, "10.0.0.22:1", form("ADMIN")).await;
    assert_eq!(
        taken.status,
        StatusCode::CREATED,
        "a taken username gets the same answer"
    );
    let names: Vec<String> = directory(router, &admin)
        .await
        .signup_requests
        .into_iter()
        .map(|r| r.username)
        .collect();
    assert_eq!(names, ["quiet"], "the request for a taken name is dropped");
}

#[tokio::test]
async fn signups_from_one_address_are_limited() {
    let (server, _) = with_admin().await;
    let router = &server.router;
    for n in 0..6 {
        let reply = sign_up(router, "10.0.0.23:1", form(&format!("crowd{n}"))).await;
        assert_eq!(reply.status, StatusCode::CREATED);
    }
    let refused = sign_up(router, "10.0.0.23:1", form("crowd6")).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.envelope().code, "locked");
    let elsewhere = sign_up(router, "10.0.0.24:1", form("other")).await;
    assert_eq!(elsewhere.status, StatusCode::CREATED);
}

#[tokio::test]
async fn last_admin_protected() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    let me = directory(router, &admin).await.users[0].clone();

    let demote = set_role(router, &admin, me.id, "operator").await;
    assert_eq!(demote.status, StatusCode::CONFLICT);
    assert_eq!(demote.envelope().code, "last_admin");
    let delete = call(
        router,
        "DELETE",
        &format!("/api/auth/v1/users/{}", me.id),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(delete.envelope().code, "last_admin");

    let second = approved(router, &admin, "deputy").await;
    assert_eq!(
        set_role(router, &admin, second.id, "admin").await.status,
        StatusCode::OK
    );
    let deputy = login(router, "10.0.0.30:1", "deputy", PASSWORD)
        .await
        .session_cookie();
    let demoted = set_role(router, &deputy, me.id, "operator").await;
    assert_eq!(demoted.status, StatusCode::OK, "another admin remains");
    assert_eq!(demoted.json::<User>().role, accounts::AccountRole::Operator);
    let last = call(
        router,
        "DELETE",
        &format!("/api/auth/v1/users/{}", second.id),
        HOME,
        Some(&deputy),
        None,
    )
    .await;
    assert_eq!(
        last.envelope().code,
        "last_admin",
        "deputy is now the last admin"
    );
    let roles: Vec<_> = directory(router, &deputy)
        .await
        .users
        .into_iter()
        .map(|u| (u.username, u.role))
        .collect();
    assert_eq!(
        roles,
        [
            ("admin".to_owned(), accounts::AccountRole::Operator),
            ("deputy".to_owned(), accounts::AccountRole::Admin),
        ]
    );
}

#[tokio::test]
async fn an_operator_cannot_manage_users_or_raise_itself() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    let pilot = approved(router, &admin, "pilot").await;
    let cookie = login(router, "10.0.0.31:1", "pilot", PASSWORD)
        .await
        .session_cookie();
    let raise = set_role(router, &cookie, pilot.id, "admin").await;
    assert_eq!(raise.status, StatusCode::FORBIDDEN);
    assert_eq!(raise.envelope().code, "forbidden");
    for (method, path, body) in [
        ("GET", "/api/auth/v1/users".to_owned(), None),
        (
            "POST",
            format!("/api/auth/v1/users/{}/reset-password", pilot.id),
            Some(json!({ "password": "another password" })),
        ),
        ("DELETE", "/api/auth/v1/users/1".to_owned(), None),
        (
            "POST",
            "/api/auth/v1/signup-requests/1/approve".to_owned(),
            None,
        ),
        (
            "POST",
            "/api/auth/v1/signup-requests/1/reject".to_owned(),
            None,
        ),
    ] {
        let reply = call(router, method, &path, HOME, Some(&cookie), body).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    let still = directory(router, &admin).await;
    assert_eq!(still.users[1].role, accounts::AccountRole::Operator);
}

#[tokio::test]
async fn reset_password_forces_a_change_and_never_applies_to_self() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    let pilot = approved(router, &admin, "pilot").await;
    let me = directory(router, &admin).await.users[0].id;
    let path = |id: i64| format!("/api/auth/v1/users/{id}/reset-password");
    let own = call(
        router,
        "POST",
        &path(me),
        HOME,
        Some(&admin),
        Some(json!({ "password": "temporary pass" })),
    )
    .await;
    assert_eq!(own.envelope().code, "cannot_reset_self");
    let weak = call(
        router,
        "POST",
        &path(pilot.id),
        HOME,
        Some(&admin),
        Some(json!({ "password": "short" })),
    )
    .await;
    assert_eq!(weak.envelope().code, "weak_password");
    let reset = call(
        router,
        "POST",
        &path(pilot.id),
        HOME,
        Some(&admin),
        Some(json!({ "password": "temporary pass" })),
    )
    .await;
    assert_eq!(reset.status, StatusCode::NO_CONTENT);
    let old = login(router, "10.0.0.32:1", "pilot", PASSWORD).await;
    assert_eq!(old.envelope().code, "invalid_credentials");
    let new = login(router, "10.0.0.32:1", "pilot", "temporary pass").await;
    assert!(new.json::<accounts::Me>().must_change);
    let unknown = call(
        router,
        "POST",
        &path(9999),
        HOME,
        Some(&admin),
        Some(json!({ "password": "temporary pass" })),
    )
    .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown.envelope().code, "user_not_found");
}

#[tokio::test]
async fn approving_a_name_taken_since_the_request_keeps_the_request() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    sign_up(router, "10.0.0.33:1", form("twin")).await;
    let request = directory(router, &admin).await.signup_requests[0].id;
    server
        .cli()
        .execute(
            "INSERT INTO users (username, password_hash, role, must_change)
             VALUES ('Twin', 'x', 'operator', 0)",
            [],
        )
        .unwrap();
    let second = call(
        router,
        "POST",
        &format!("/api/auth/v1/signup-requests/{request}/approve"),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(second.status, StatusCode::CONFLICT);
    assert_eq!(second.envelope().code, "username_taken");
    assert_eq!(directory(router, &admin).await.signup_requests.len(), 1);
}

#[tokio::test]
async fn every_admin_action_is_audited() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    let pilot = approved(router, &admin, "pilot").await;
    set_role(router, &admin, pilot.id, "admin").await;
    call(
        router,
        "POST",
        &format!("/api/auth/v1/users/{}/reset-password", pilot.id),
        HOME,
        Some(&admin),
        Some(json!({ "password": "temporary pass" })),
    )
    .await;
    call(
        router,
        "DELETE",
        &format!("/api/auth/v1/users/{}", pilot.id),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    sign_up(router, "10.0.0.35:1", form("stranger")).await;
    let id = directory(router, &admin).await.signup_requests[0].id;
    call(
        router,
        "POST",
        &format!("/api/auth/v1/signup-requests/{id}/reject"),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    let rows = || -> Vec<(String, String, String)> {
        server
            .cli()
            .prepare(
                "SELECT actor, kind, result FROM audit_events
                 WHERE (kind LIKE 'accounts.signup%' OR kind LIKE 'accounts.user%')
                   AND target LIKE '/api/%' ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    // The second phase is written after the response.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while rows()
        .iter()
        .any(|(_, _, result)| result == "result_unknown")
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let expected: Vec<(String, String, String)> = [
        "accounts.signup_approve",
        "accounts.user_role",
        "accounts.user_password_reset",
        "accounts.user_delete",
        "accounts.signup_reject",
    ]
    .into_iter()
    .map(|kind| {
        (
            "user:admin".to_owned(),
            kind.to_owned(),
            "accepted".to_owned(),
        )
    })
    .collect();
    assert_eq!(rows(), expected);
}

#[tokio::test]
async fn admin_audit_rows_name_the_account_and_its_role() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    let pilot = approved(router, &admin, "pilot").await;
    set_role(router, &admin, pilot.id, "admin").await;
    call(
        router,
        "DELETE",
        &format!("/api/auth/v1/users/{}", pilot.id),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    sign_up(router, "10.0.0.36:1", form("stranger")).await;
    let request = directory(router, &admin).await.signup_requests[0].id;
    call(
        router,
        "POST",
        &format!("/api/auth/v1/signup-requests/{request}/reject"),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    let rows: Vec<(String, String, serde_json::Value)> = server
        .cli()
        .prepare(
            "SELECT kind, target, params_json FROM audit_events
             WHERE target NOT LIKE '/api/%'
               AND (kind LIKE 'accounts.signup%' OR kind LIKE 'accounts.user%')
             ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            let params: String = row.get(2)?;
            Ok((
                row.get(0)?,
                row.get(1)?,
                serde_json::from_str(&params).unwrap(),
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let user = format!("users/{}", pilot.id);
    let expected = vec![
        (
            "accounts.signup_approve".to_owned(),
            user.clone(),
            json!({ "username": "pilot", "role": "operator" }),
        ),
        (
            "accounts.user_role".to_owned(),
            user.clone(),
            json!({ "username": "pilot", "role": "admin" }),
        ),
        (
            "accounts.user_delete".to_owned(),
            user,
            json!({ "username": "pilot", "role": "admin" }),
        ),
        (
            "accounts.signup_reject".to_owned(),
            format!("signup-requests/{request}"),
            json!({ "username": "stranger", "role": "operator" }),
        ),
    ];
    assert_eq!(rows, expected);
    let leaked: i64 = server
        .cli()
        .query_row(
            "SELECT count(*) FROM audit_events WHERE params_json LIKE ?1",
            [format!("%{PASSWORD}%")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(leaked, 0, "no audit row holds a password");
}

fn pending_usernames(server: &TestServer) -> Vec<String> {
    server
        .cli()
        .prepare("SELECT username FROM signup_requests ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn a_pending_request_keeps_its_name() {
    let (server, admin) = with_admin().await;
    let router = &server.router;
    sign_up(router, "10.0.1.1:1", form("pilot")).await;
    let mut again = form("Pilot");
    again["name"] = json!("Mallory");
    assert_eq!(
        sign_up(router, "10.0.2.1:1", again).await.status,
        StatusCode::CREATED,
        "the same answer, so the form reveals nothing"
    );
    let requests = directory(router, &admin).await.signup_requests;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].username, "pilot");
    assert_ne!(
        requests[0].name, "Mallory",
        "the first request is not replaced"
    );
}

#[tokio::test]
async fn requests_older_than_30_days_are_dropped() {
    let (server, _admin) = with_admin().await;
    server
        .cli()
        .execute(
            "INSERT INTO signup_requests (username, password_hash, name, organization, contact, created_at)
             VALUES ('stale', 'x', '', '', '', strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-31 days')),
                    ('recent', 'x', '', '', '', strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-29 days'))",
            [],
        )
        .unwrap();
    sign_up(&server.router, "10.0.3.1:1", form("pilot")).await;
    assert_eq!(pending_usernames(&server), ["recent", "pilot"]);
}

#[tokio::test]
async fn a_full_queue_drops_new_requests_with_the_same_answer() {
    let (server, _admin) = with_admin().await;
    server
        .cli()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
             INSERT INTO signup_requests (username, password_hash, name, organization, contact)
             SELECT 'waiting' || i, 'x', '', '', '' FROM n",
            [],
        )
        .unwrap();
    let late = sign_up(&server.router, "10.0.4.1:1", form("late")).await;
    assert_eq!(late.status, StatusCode::CREATED);
    let pending = pending_usernames(&server);
    assert_eq!(pending.len(), 200);
    assert!(!pending.iter().any(|name| name == "late"));
}

/// #137: a deleted user's or request's id is never given again, so a stale page or a retried
/// request cannot reach a newer row under the same id.
#[tokio::test]
async fn deleted_ids_are_never_given_again() {
    let (server, admin) = with_admin().await;
    let router = &server.router;

    let gone = approved(router, &admin, "leaving").await;
    let delete = call(
        router,
        "DELETE",
        &format!("/api/auth/v1/users/{}", gone.id),
        HOME,
        Some(&admin),
        None,
    )
    .await;
    assert!(delete.status.is_success(), "{:?}", delete.status);
    let next = approved(router, &admin, "joining").await;
    assert!(
        next.id > gone.id,
        "user {} took the deleted user's id {}",
        next.id,
        gone.id
    );

    sign_up(router, "10.0.0.60:1", form("refused")).await;
    let refused = directory(router, &admin).await.signup_requests[0].id;
    let reject = format!("/api/auth/v1/signup-requests/{refused}/reject");
    let reply = call(router, "POST", &reject, HOME, Some(&admin), None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    sign_up(router, "10.0.0.61:1", form("stranger")).await;
    let stranger = directory(router, &admin).await.signup_requests[0].id;
    assert!(stranger > refused, "the new request took the rejected id");
    let stale = format!("/api/auth/v1/signup-requests/{refused}/approve");
    let reply = call(router, "POST", &stale, HOME, Some(&admin), None).await;
    assert_eq!(reply.envelope().code, "signup_request_not_found");
    assert_eq!(directory(router, &admin).await.signup_requests.len(), 1);
}
