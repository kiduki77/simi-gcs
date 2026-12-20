mod common;

use std::net::SocketAddr;

use accounts::service_token::{NewServiceToken, ServiceToken, TokenScope};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use common::{HOME, HOST, Reply, TestServer, create_first_admin, server};
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec, Routes, Scope};
use tower::ServiceExt;

const PEER: &str = "6c1a8f0e2b3d4c5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6";

/// Answers the caller's actor, on a route only a `sim_attach` token passes.
#[utoipa::path(get, path = "/sim", responses((status = 200, body = String)))]
async fn sim_route(actor: Actor) -> String {
    match actor {
        Actor::Service { name, scope } => format!("{name}:{scope:?}"),
        Actor::User { .. } => "user".to_owned(),
    }
}

fn sim_routes() -> Routes {
    Routes::new().route(
        simi_http::handler!(sim_route),
        RouteSpec {
            auth: Auth::ServiceToken(Scope::SimAttach),
            audit: Audit::NotAudited("read only"),
            assistant: AssistantClass::Forbidden,
        },
    )
}

async fn call(
    server: &TestServer,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    bearer: Option<&str>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST)
        .extension(ConnectInfo(HOME.parse::<SocketAddr>().unwrap()));
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    if let Some(bearer) = bearer {
        request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let response = server
        .router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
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

fn admin() -> Actor {
    Actor::User {
        id: 1,
        username: "admin".to_owned(),
        role: Role::Admin,
    }
}

async fn issue(server: &TestServer, name: &str, peer: &str) -> (ServiceToken, String) {
    let issued = server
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
        .unwrap();
    (issued.token, issued.secret.expose().to_owned())
}

fn audit_rows(server: &TestServer) -> Vec<(String, String, String, String)> {
    let conn = server.cli();
    let mut statement = conn
        .prepare("SELECT actor, kind, target, params_json FROM audit_events ORDER BY id")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn token_scope_limits_routes() {
    let server = server(accounts::RESYNC_EVERY, sim_routes()).await;
    let cookie = create_first_admin(&server.router, "admin", "correct horse")
        .await
        .session_cookie();
    let (_, token) = issue(&server, "studio-a", PEER).await;

    let reply = call(&server, "GET", "/api/test/v1/sim", None, Some(&token)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(String::from_utf8(reply.body).unwrap(), "studio-a:SimAttach");

    for (method, path) in [
        ("GET", "/api/auth/v1/me"),
        ("POST", "/api/auth/v1/logout"),
        ("GET", "/api/platform/v1/service-tokens"),
        ("POST", "/api/platform/v1/service-tokens/1/revoke"),
    ] {
        let reply = call(&server, method, path, None, Some(&token)).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(reply.envelope().code, "forbidden", "{method} {path}");
    }
    let reply = call(
        &server,
        "GET",
        "/api/auth/v1/me",
        Some(&cookie),
        Some(&token),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::FORBIDDEN,
        "a token beside a cookie still acts only as the service"
    );

    let reply = call(&server, "GET", "/api/test/v1/sim", Some(&cookie), None).await;
    assert_eq!(
        reply.status,
        StatusCode::FORBIDDEN,
        "a session is not a token"
    );
    let reply = call(&server, "GET", "/api/test/v1/sim", None, Some("simi_st_00")).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.envelope().code, "service_token_invalid");
}

#[tokio::test]
async fn token_hash_only() {
    let server = server(accounts::RESYNC_EVERY, sim_routes()).await;
    let cookie = admin_cookie(&server).await;
    let (issued, token) = issue(&server, "studio-a", PEER).await;
    let hash: String = server
        .cli()
        .query_row(
            "SELECT hash FROM service_tokens WHERE id = ?1",
            [issued.id],
            |row| row.get(0),
        )
        .unwrap();
    use sha2::Digest;
    assert_eq!(hash, hex::encode(sha2::Sha256::digest(token.as_bytes())));

    let secret_part = &token["simi_st_".len()..];
    for row in audit_rows(&server) {
        assert!(!format!("{row:?}").contains(secret_part), "{row:?}");
    }
    let listed = call(
        &server,
        "GET",
        "/api/platform/v1/service-tokens",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(listed.status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&listed.body).contains(secret_part));
    drop(server.router);
    drop(server.accounts);
    let wal = server.db.with_extension("db-wal");
    for file in [&server.db, &wal] {
        if let Ok(bytes) = std::fs::read(file) {
            assert!(
                !bytes
                    .windows(secret_part.len())
                    .any(|window| window == secret_part.as_bytes()),
                "{} holds the token",
                file.display()
            );
        }
    }
}

async fn admin_cookie(server: &TestServer) -> String {
    create_first_admin(&server.router, "admin", "correct horse")
        .await
        .session_cookie()
}

#[tokio::test]
async fn issue_and_revoke_are_audited_and_a_revoked_token_is_refused() {
    let server = server(accounts::RESYNC_EVERY, sim_routes()).await;
    let cookie = admin_cookie(&server).await;
    let (first, first_token) = issue(&server, "studio-a", PEER).await;
    let (second, second_token) = issue(&server, "studio-a", PEER).await;
    let reply = call(&server, "GET", "/api/test/v1/sim", None, Some(&first_token)).await;
    assert_eq!(
        reply.status,
        StatusCode::UNAUTHORIZED,
        "pairing the same Studio again replaces its token"
    );

    let path = format!("/api/platform/v1/service-tokens/{}/revoke", second.id);
    let reply = call(&server, "POST", &path, Some(&cookie), None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.json::<ServiceToken>().revoked_at_ms.is_some());
    let reply = call(&server, "POST", &path, Some(&cookie), None).await;
    assert_eq!(reply.status, StatusCode::OK, "a repeat revoke is a no-op");
    let reply = call(
        &server,
        "GET",
        "/api/test/v1/sim",
        None,
        Some(&second_token),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.envelope().code, "service_token_invalid");
    let reply = call(
        &server,
        "POST",
        "/api/platform/v1/service-tokens/999/revoke",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(reply.envelope().code, "service_token_not_found");

    let rows: Vec<_> = audit_rows(&server)
        .into_iter()
        .filter(|(_, kind, _, _)| kind.starts_with("accounts.service_token"))
        .collect();
    let summary: Vec<(&str, &str, &str)> = rows
        .iter()
        .map(|(actor, kind, target, _)| (actor.as_str(), kind.as_str(), target.as_str()))
        .collect();
    let first_target = format!("service_tokens/{}", first.id);
    let second_target = format!("service_tokens/{}", second.id);
    assert_eq!(
        summary,
        [
            (
                "user:admin",
                "accounts.service_token.issue",
                first_target.as_str()
            ),
            (
                "user:admin",
                "accounts.service_token.issue",
                second_target.as_str()
            ),
            (
                "user:admin",
                "accounts.service_token.revoke",
                first_target.as_str()
            ),
            (
                "user:admin",
                "accounts.service_token.revoke",
                second_target.as_str()
            ),
        ]
    );
    let params: serde_json::Value = serde_json::from_str(&rows[1].3).unwrap();
    assert_eq!(params["replaced"], serde_json::json!([first.id]));
    assert_eq!(params["peer_fingerprint"], PEER);
    let params: serde_json::Value = serde_json::from_str(&rows[2].3).unwrap();
    assert_eq!(
        params["replaced_by"], second.id,
        "re-pairing names the token it revoked"
    );
}

#[tokio::test]
async fn an_issuer_who_lost_the_admin_role_issues_nothing() {
    let server = server(accounts::RESYNC_EVERY, sim_routes()).await;
    admin_cookie(&server).await;
    let (_, token) = issue(&server, "studio-a", PEER).await;
    server
        .cli()
        .execute("UPDATE users SET role = 'operator' WHERE id = 1", [])
        .unwrap();
    let gone = Actor::User {
        id: 99,
        username: "gone".to_owned(),
        role: Role::Admin,
    };
    for issuer in [admin(), gone] {
        let refused = server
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
            .await;
        assert_eq!(refused.err(), Some(accounts::AuthError::IssuerNotAdmin));
    }
    let reply = call(&server, "GET", "/api/test/v1/sim", None, Some(&token)).await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "a refused issue revokes nothing"
    );
}

#[tokio::test]
async fn two_live_studios_cannot_share_a_name() {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    admin_cookie(&server).await;
    issue(&server, "studio-a", PEER).await;
    let refused = server
        .accounts
        .issue_service_token(
            &admin(),
            NewServiceToken {
                name: " studio-a ".to_owned(),
                scope: TokenScope::SimAttach,
                peer_fingerprint: "ee".to_owned(),
                studio_addr: None,
            },
        )
        .await;
    assert_eq!(
        refused.err(),
        Some(accounts::AuthError::ServiceTokenNameTaken)
    );
}
