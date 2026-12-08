mod common;

use std::time::Duration;

use accounts::{AccountRole, FirstAdminStatus, Me};
use axum::http::{StatusCode, header};
use common::{HOME, INSTALL_TOKEN, Reply, call, create_first_admin, login, plant_session, server};
use simi_http::Routes;

const PASSWORD: &str = "correct horse battery";

fn code(reply: &Reply) -> String {
    reply.envelope().code
}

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
    assert_eq!(code(&wrong_token), "install_token_invalid");

    let weak = create_first_admin(router, "admin", "short").await;
    assert_eq!(code(&weak), "weak_password");

    let attempts: Vec<_> = (0..8)
        .map(|i| {
            let router = router.clone();
            tokio::spawn(async move {
                create_first_admin(&router, &format!("admin{i}"), PASSWORD).await
            })
        })
        .collect();
    let mut created = Vec::new();
    for attempt in attempts {
        let reply = attempt.await.unwrap();
        match reply.status {
            StatusCode::CREATED => created.push(reply),
            StatusCode::CONFLICT => assert_eq!(code(&reply), "first_admin_exists"),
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
    assert_eq!(code(&again), "first_admin_exists");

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
async fn an_empty_or_short_install_token_file_opens_nothing() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;
    for (file, presented) in [
        ("", ""),
        ("\n", ""),
        ("0123456789abcdef", "0123456789abcdef"),
    ] {
        std::fs::write(&server.install_token, file).unwrap();
        let reply = call(
            router,
            "POST",
            "/api/auth/v1/first-admin",
            HOME,
            None,
            Some(serde_json::json!({
                "username": "admin", "password": PASSWORD, "install_token": presented,
            })),
        )
        .await;
        assert_eq!(code(&reply), "install_token_invalid", "file {file:?}");
    }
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
    assert_eq!(code(&anonymous), "unauthorized");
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
    assert_eq!(code(&forged), "session_expired");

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
    assert_eq!(code(&after), "session_expired");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cookie_is_stored_only_as_its_hash() {
    use sha2::Digest;
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    create_first_admin(&server.router, "admin", PASSWORD).await;
    let cookie = login(&server.router, HOME, "admin", PASSWORD)
        .await
        .session_cookie();
    let token = cookie.trim_start_matches("simi_session=");
    let stored: Vec<String> = server
        .cli()
        .prepare("SELECT id_hash FROM sessions")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        !stored.iter().any(|id| id == token),
        "raw token in the table"
    );
    let expected = hex::encode(sha2::Sha256::digest(token.as_bytes()));
    assert!(stored.contains(&expected), "{stored:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn successful_logins_and_the_first_admin_are_audited() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;
    create_first_admin(router, "admin", PASSWORD).await;
    login(router, HOME, "admin", "wrong password").await;
    login(router, HOME, "admin", PASSWORD).await;
    let rows: Vec<(String, String, String, String)> = server
        .cli()
        .prepare("SELECT actor, kind, params_json, result FROM audit_events ORDER BY id")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let address = r#"{"address":"10.0.0.7"}"#;
    assert_eq!(
        rows,
        [
            ("user:admin", "accounts.first_admin", address, "accepted"),
            ("user:admin", "accounts.login", address, "accepted"),
        ]
        .map(|(a, b, c, d)| (a.to_owned(), b.to_owned(), c.to_owned(), d.to_owned())),
        "one row per success, none for the failure"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn login_lockout() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;
    create_first_admin(router, "admin", PASSWORD).await;

    for attempt in 1..=6 {
        let reply = login(router, HOME, "admin", "wrong password").await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "attempt {attempt}");
        assert_eq!(code(&reply), "invalid_credentials");
    }
    let unknown = login(router, HOME, "nobody", "wrong password").await;
    assert_eq!(
        code(&unknown),
        "invalid_credentials",
        "an unknown username gets the same answer"
    );

    let locked = login(router, HOME, "ADMIN", PASSWORD).await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    let envelope = locked.envelope();
    assert_eq!(envelope.code, "locked");
    assert_eq!(
        envelope.params["retry_after_s"], 2,
        "sixth failure locks for 2 s"
    );
    assert_eq!(locked.headers[header::RETRY_AFTER], "2");
    let owner = login(router, "10.0.0.9:1", "admin", PASSWORD).await;
    assert_eq!(
        owner.status,
        StatusCode::OK,
        "failures from one host do not lock the user out elsewhere"
    );

    server.clock.advance(Duration::from_millis(1500));
    let still = login(router, HOME, "admin", PASSWORD).await;
    assert_eq!(
        still.envelope().params["retry_after_s"],
        1,
        "the wait left is rounded up to whole seconds"
    );
    assert_eq!(still.headers[header::RETRY_AFTER], "1");

    server.clock.advance(Duration::from_millis(500));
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
        code(&from_crowd),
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

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_logins_evaluate_no_more_guesses_than_the_limit() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;
    create_first_admin(router, "admin", PASSWORD).await;

    let attempts: Vec<_> = (0..200)
        .map(|_| {
            let router = router.clone();
            tokio::spawn(async move { login(&router, HOME, "admin", "wrong password").await })
        })
        .collect();
    let (mut evaluated, mut refused) = (0, 0);
    for attempt in attempts {
        let reply = attempt.await.unwrap();
        match code(&reply).as_str() {
            "invalid_credentials" => evaluated += 1,
            "locked" => refused += 1,
            other => panic!("unexpected {other}"),
        }
    }
    assert!(
        (1..=6).contains(&evaluated),
        "{evaluated} guesses evaluated, the limit is 6"
    );
    assert_eq!(evaluated + refused, 200, "every other attempt is refused");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_success_clears_the_count() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;
    create_first_admin(router, "admin", PASSWORD).await;
    for _ in 0..5 {
        login(router, HOME, "admin", "wrong password").await;
    }
    assert_eq!(
        login(router, HOME, "admin", PASSWORD).await.status,
        StatusCode::OK
    );
    for attempt in 1..=6 {
        let reply = login(router, HOME, "admin", "wrong password").await;
        assert_eq!(
            code(&reply),
            "invalid_credentials",
            "failure {attempt} after a success is free again"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_requests_are_refused_without_counting() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;
    create_first_admin(router, "admin", PASSWORD).await;

    let long_name = "a".repeat(65);
    for _ in 0..30 {
        let reply = login(router, HOME, &long_name, "wrong password").await;
        assert_eq!(code(&reply), "invalid_credentials");
    }
    assert_eq!(
        login(router, HOME, "admin", PASSWORD).await.status,
        StatusCode::OK,
        "names no account can have are not counted against the address"
    );

    let huge = login(router, HOME, "admin", &"x".repeat(9 * 1024)).await;
    assert_eq!(huge.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(code(&huge), "payload_too_large");
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_restart_only_live_sessions_are_honoured() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let router = &server.router;
    create_first_admin(router, "admin", PASSWORD).await;
    let live = login(router, HOME, "admin", PASSWORD)
        .await
        .session_cookie();
    let logged_out = login(router, HOME, "admin", PASSWORD)
        .await
        .session_cookie();
    let out = call(
        router,
        "POST",
        "/api/auth/v1/logout",
        HOME,
        Some(&logged_out),
        None,
    )
    .await;
    assert_eq!(out.status, StatusCode::NO_CONTENT);
    let hour = Duration::from_secs(3600);
    let past_absolute = plant_session(&server, 25 * hour, Duration::ZERO);
    let past_idle = plant_session(&server, 10 * hour, 9 * hour);

    let server = server.restart().await;
    let router = &server.router;
    let me = |cookie: String| async move {
        call(router, "GET", "/api/auth/v1/me", HOME, Some(&cookie), None).await
    };
    assert_eq!(me(live).await.status, StatusCode::OK, "a live session");
    for (name, cookie) in [
        ("logged out", logged_out),
        ("past 24 h", past_absolute),
        ("idle 8 h", past_idle),
    ] {
        assert_eq!(code(&me(cookie).await), "session_expired", "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_resync_deletes_revoked_and_expired_rows() {
    let server = server(Duration::from_millis(100), Routes::new()).await;
    let router = &server.router;
    create_first_admin(router, "admin", PASSWORD).await;
    let logged_out = login(router, HOME, "admin", PASSWORD)
        .await
        .session_cookie();
    call(
        router,
        "POST",
        "/api/auth/v1/logout",
        HOME,
        Some(&logged_out),
        None,
    )
    .await;
    plant_session(&server, Duration::from_secs(25 * 3600), Duration::ZERO);
    let rows = || -> i64 {
        server
            .cli()
            .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
            .unwrap()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while rows() != 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "{} rows left, want only the first admin's live session",
            rows()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
