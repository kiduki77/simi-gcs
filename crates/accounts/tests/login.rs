mod common;

use std::time::Duration;

use accounts::{AccountRole, FirstAdminStatus, Me};
use axum::http::{StatusCode, header};
use common::{HOME, INSTALL_TOKEN, call, create_first_admin, login, server};
use simi_http::Routes;

const PASSWORD: &str = "correct horse battery";

#[tokio::test(flavor = "multi_thread")]
async fn first_admin_once() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;

    let status = call(router, "GET", "/api/auth/v1/first-admin", HOME, None, None).await;
    assert_eq!(
        status.json::<FirstAdminStatus>(),
        FirstAdminStatus { needed: true }
    );

    let wrong_token = call(
        router,
        "POST",
        "/api/auth/v1/first-admin",
        HOME,
        None,
        Some(serde_json::json!({
            "username": "admin", "password": PASSWORD, "install_token": "guess",
        })),
    )
    .await;
    assert_eq!(wrong_token.status, StatusCode::FORBIDDEN);
    assert_eq!(wrong_token.envelope().code, "install_token_invalid");

    let weak = create_first_admin(router, "admin", "short").await;
    assert_eq!(weak.envelope().code, "weak_password");

    let attempts = (0..8).map(|i| {
        let router = router.clone();
        tokio::spawn(
            async move { create_first_admin(&router, &format!("admin{i}"), PASSWORD).await },
        )
    });
    let mut created = Vec::new();
    for attempt in attempts {
        let reply = attempt.await.unwrap();
        match reply.status {
            StatusCode::CREATED => created.push(reply),
            StatusCode::CONFLICT => assert_eq!(reply.envelope().code, "first_admin_exists"),
            other => panic!(
                "unexpected {other}: {}",
                String::from_utf8_lossy(&reply.body)
            ),
        }
    }
    assert_eq!(
        created.len(),
        1,
        "exactly one concurrent request creates the admin"
    );
    let admin = &created[0];
    let me: Me = admin.json();
    assert_eq!(me.role, AccountRole::Admin);
    assert!(!me.must_change);

    assert!(
        !server.install_token.exists(),
        "the install token is retired"
    );
    let status = call(router, "GET", "/api/auth/v1/first-admin", HOME, None, None).await;
    assert_eq!(
        status.json::<FirstAdminStatus>(),
        FirstAdminStatus { needed: false }
    );

    std::fs::write(&server.install_token, INSTALL_TOKEN).unwrap();
    let again = create_first_admin(router, "intruder", PASSWORD).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(again.envelope().code, "first_admin_exists");

    let cookie = admin.session_cookie();
    let read = call(router, "GET", "/api/auth/v1/me", HOME, Some(&cookie), None).await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(
        read.json::<Me>(),
        me,
        "the first admin is logged in at once"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn login_sets_a_strict_cookie_and_logout_ends_it() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;
    create_first_admin(router, "Pilot", PASSWORD).await;

    let reply = login(router, HOME, "pilot", PASSWORD).await;
    assert_eq!(reply.status, StatusCode::OK);
    let set_cookie = reply.headers[header::SET_COOKIE].to_str().unwrap();
    assert!(
        set_cookie.ends_with("; Path=/api; HttpOnly; SameSite=Strict"),
        "{set_cookie}"
    );
    let cookie = reply.session_cookie();
    let token = cookie.trim_start_matches("simi_session=");
    assert_eq!(token.len(), 64);
    assert!(
        !String::from_utf8_lossy(&reply.body).contains(token),
        "the token rides only in the cookie"
    );
    let me: Me = call(router, "GET", "/api/auth/v1/me", HOME, Some(&cookie), None)
        .await
        .json();
    assert_eq!(me.username, "Pilot");

    let anonymous = call(router, "GET", "/api/auth/v1/me", HOME, None, None).await;
    assert_eq!(anonymous.envelope().code, "unauthorized");
    let forged = call(
        router,
        "GET",
        "/api/auth/v1/me",
        HOME,
        Some("simi_session=00ff"),
        None,
    )
    .await;
    assert_eq!(forged.status, StatusCode::UNAUTHORIZED);
    assert_eq!(forged.envelope().code, "session_expired");

    let out = call(
        router,
        "POST",
        "/api/auth/v1/logout",
        HOME,
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(out.status, StatusCode::NO_CONTENT);
    assert!(
        out.headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    let after = call(router, "GET", "/api/auth/v1/me", HOME, Some(&cookie), None).await;
    assert_eq!(after.envelope().code, "session_expired");
}

#[tokio::test(flavor = "multi_thread")]
async fn login_lockout() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;
    create_first_admin(router, "admin", PASSWORD).await;

    for attempt in 1..=6 {
        let reply = login(router, HOME, "admin", "wrong password").await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "attempt {attempt}");
        assert_eq!(reply.envelope().code, "invalid_credentials");
    }
    let unknown = login(router, HOME, "nobody", "wrong password").await;
    assert_eq!(
        unknown.envelope().code,
        "invalid_credentials",
        "an unknown username gets the same answer"
    );

    let locked = login(router, "10.0.0.9:1", "ADMIN", PASSWORD).await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    let envelope = locked.envelope();
    assert_eq!(envelope.code, "locked");
    assert_eq!(
        envelope.params["retry_after_s"], 2,
        "sixth failure locks for 2 s"
    );
    assert_eq!(locked.headers[header::RETRY_AFTER], "2");

    tokio::time::sleep(Duration::from_millis(2100)).await;
    let reply = login(router, HOME, "admin", PASSWORD).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "the lock lifts after retry_after_s"
    );

    let crowd = "10.0.0.20:1";
    for i in 0..21 {
        login(router, crowd, &format!("guess{i}"), "wrong password").await;
    }
    let from_crowd = login(router, crowd, "admin", PASSWORD).await;
    assert_eq!(
        from_crowd.envelope().code,
        "locked",
        "the address is locked after 21 failures"
    );
    let elsewhere = login(router, HOME, "admin", PASSWORD).await;
    assert_eq!(
        elsewhere.status,
        StatusCode::OK,
        "other addresses still log in"
    );
}
