mod common;

use std::time::{Duration, UNIX_EPOCH};

use accounts::Clock;
use accounts::service_token::{NewServiceToken, ServiceToken, TokenScope};
use axum::http::StatusCode;
use common::{HOME, TestServer, call, create_first_admin, server};
use simi_http::{Actor, Role, Routes};

const STUDIO: &str = "6c1a8f0e2b3d4c5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6";
const OTHER: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn admin() -> Actor {
    Actor::User {
        id: 1,
        username: "admin".to_owned(),
        role: Role::Admin,
    }
}

async fn pair(server: &TestServer, name: &str, peer: &str) -> ServiceToken {
    server
        .accounts
        .issue_service_token(
            &admin(),
            NewServiceToken {
                name: name.to_owned(),
                scope: TokenScope::SimAttach,
                peer_fingerprint: peer.to_owned(),
                studio_addr: None,
            },
        )
        .await
        .unwrap()
        .token
}

fn now_ms(server: &TestServer) -> i64 {
    let wall = Clock::from(server.clock.clone()).wall();
    i64::try_from(wall.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

#[tokio::test]
async fn live_studio_peer_follows_the_token() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let cookie = create_first_admin(&server.router, "admin", "correct horse")
        .await
        .session_cookie();

    assert_eq!(
        server.accounts.live_studio(STUDIO).await.unwrap(),
        None,
        "no token pins the fingerprint yet"
    );
    let token = pair(&server, "studio-a", STUDIO).await;
    assert_eq!(
        server.accounts.live_studio(STUDIO).await.unwrap(),
        Some("studio-a".to_owned()),
        "a live token names its Studio"
    );
    assert_eq!(
        server.accounts.live_studio(OTHER).await.unwrap(),
        None,
        "an unknown fingerprint is no Studio"
    );

    let revoked = call(
        &server.router,
        "POST",
        &format!("/api/platform/v1/service-tokens/{}/revoke", token.id),
        HOME,
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(revoked.status, StatusCode::OK);
    assert_eq!(
        server.accounts.live_studio(STUDIO).await.unwrap(),
        None,
        "a revoked token pins nothing"
    );

    let token = pair(&server, "studio-b", OTHER).await;
    server
        .cli()
        .execute(
            "UPDATE service_tokens SET expires_at = ?1 WHERE id = ?2",
            (now_ms(&server) + 1_000, token.id),
        )
        .unwrap();
    assert_eq!(
        server.accounts.live_studio(OTHER).await.unwrap(),
        Some("studio-b".to_owned()),
        "a token before its expiry is live"
    );
    server.clock.advance(Duration::from_secs(2));
    assert_eq!(
        server.accounts.live_studio(OTHER).await.unwrap(),
        None,
        "an expired token pins nothing"
    );
}
