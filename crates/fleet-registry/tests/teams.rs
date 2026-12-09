//! `/api/fleet/v1/teams` and `/api/fleet/v1/readiness` over HTTP.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_registry::Registry;
use ops_api::Sysid;
use ops_api::readiness::{Check, Outcome, Readiness, ReadinessBook, ReadinessStatus};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";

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
    registry: Registry,
    store: Store,
    readiness: watch::Sender<ReadinessBook>,
    _dir: TempDir,
}

/// Vehicles 1 to 4 registered, no team.
async fn server() -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_registry::MIGRATIONS])
        .await
        .unwrap();
    let registry = Registry::open(store.clone()).await.unwrap();
    let readiness = watch::Sender::new(ReadinessBook::default());
    let fleet = fleet_registry::readiness::spawn(readiness.subscribe(), &registry);
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, registry.routes())
        .nest(PREFIX, Registry::readiness_routes(fleet))
        .into_parts();
    let server = Server {
        router,
        registry,
        store,
        readiness,
        _dir: dir,
    };
    for sysid in 1..=4 {
        let (status, _) = server
            .admin(
                "PATCH",
                &format!("/vehicles/{sysid}"),
                Some(json!({ "name": format!("v{sysid}") })),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    server
}

impl Server {
    async fn call(
        &self,
        method: &str,
        path: &str,
        actor: &str,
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
        self.call(method, path, ADMIN, body).await
    }

    async fn team(&self, name: &str, members: &[u8]) -> String {
        let (status, team) = self
            .admin(
                "POST",
                "/teams",
                Some(json!({ "name": name, "color": "emerald", "members": members })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{team}");
        team["id"].as_str().unwrap().to_owned()
    }

    async fn audited(&self, kind: &'static str) -> Vec<Value> {
        self.store
            .read(move |conn| {
                let mut statement = conn
                    .prepare("SELECT params_json FROM audit_events WHERE kind = ?1 ORDER BY id")?;
                let rows = statement
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .iter()
            .map(|text| serde_json::from_str(text).unwrap())
            .collect()
    }

    fn judge(&self, statuses: &[(u8, ReadinessStatus)]) {
        let book: BTreeMap<Sysid, Readiness> = statuses
            .iter()
            .map(|&(n, status)| {
                let sysid = Sysid::new(n).unwrap();
                let outcome = match status {
                    ReadinessStatus::Ready => Outcome::Pass,
                    ReadinessStatus::NotReady => Outcome::Fail {
                        reason: "battery_low",
                    },
                    ReadinessStatus::Unknown => Outcome::Unknown {
                        cause: ops_api::readiness::UnknownCause::Unreachable,
                        reason: "vehicle_unreachable",
                    },
                };
                let checks = vec![Check::new("battery", outcome)];
                (
                    sysid,
                    Readiness {
                        sysid,
                        status,
                        checks,
                    },
                )
            })
            .collect();
        self.readiness.send_replace(Arc::new(book));
    }

    /// The fleet readiness once it shows `want` as the status of team `index`.
    async fn readiness_when(&self, query: &str, index: usize, want: &str) -> Value {
        for _ in 0..100 {
            let (status, body) = self
                .call("GET", &format!("/readiness{query}"), OPERATOR, None)
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if body["teams"][index]["status"] == want {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("team {index} never became {want}");
    }
}

#[tokio::test]
async fn teams_save_whole_in_one_audited_transaction() {
    let server = server().await;
    let (status, _) = server
        .call(
            "POST",
            "/teams",
            OPERATOR,
            Some(json!({ "name": "a", "color": "red", "members": [] })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "operators only read");

    let alpha = server.team("Alpha", &[2, 1]).await;
    let bravo = server.team("bravo", &[3]).await;
    let (_, list) = server.call("GET", "/teams", OPERATOR, None).await;
    assert_eq!(list["can_edit"], false);
    let listed: Vec<(&str, &Value)> = list["teams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|team| (team["name"].as_str().unwrap(), &team["members"]))
        .collect();
    assert_eq!(listed, [("Alpha", &json!([1, 2])), ("bravo", &json!([3]))]);

    let (status, moved) = server
        .admin(
            "PUT",
            &format!("/teams/{bravo}"),
            Some(json!({ "name": "Bravo", "color": "cyan", "members": [2, 4] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(
        (&moved["name"], &moved["color"], &moved["members"]),
        (&json!("Bravo"), &json!("cyan"), &json!([2, 4]))
    );
    let teams = server.registry.teams();
    let members = |id: &str| -> Vec<u8> {
        let id = fleet_registry::TeamId::parse(id).unwrap();
        teams[&id].members.iter().map(|s| s.get()).collect()
    };
    assert_eq!(members(&alpha), [1], "2 left Alpha for Bravo");
    assert_eq!(members(&bravo), [2, 4]);
    let reopened = Registry::open(server.store.clone()).await.unwrap();
    assert_eq!(
        reopened.teams(),
        server.registry.teams(),
        "kept across restarts"
    );

    assert_eq!(
        server.audited("fleet.team.update").await,
        [json!({
            "team": bravo,
            "name": "Bravo",
            "color": "cyan",
            "members": [2, 4],
            "sysids": [2, 3, 4],
            "moved": [{ "sysid": 2, "from": alpha }],
        })],
        "every vehicle that joined or left is named"
    );
    assert_eq!(
        server.audited("fleet.team.create").await[0]["sysids"],
        json!([1, 2])
    );

    let (status, deleted) = server
        .admin("DELETE", &format!("/teams/{alpha}"), None)
        .await;
    assert_eq!((status, &deleted["members"]), (StatusCode::OK, &json!([1])));
    assert_eq!(
        server.audited("fleet.team.delete").await,
        [json!({ "team": alpha, "name": "Alpha", "sysids": [1] })]
    );
    assert_eq!(
        server.registry.vehicles().len(),
        4,
        "vehicles stay registered"
    );
    let (status, error) = server
        .admin("DELETE", &format!("/teams/{alpha}"), None)
        .await;
    assert_eq!(
        (status, &error["code"]),
        (StatusCode::NOT_FOUND, &json!("team_not_found"))
    );
}

#[tokio::test]
async fn refused_saves_change_nothing() {
    let server = server().await;
    let alpha = server.team("Alpha", &[1]).await;
    let refusals = [
        (
            json!({ "name": "ALPHA", "color": "red", "members": [] }),
            StatusCode::CONFLICT,
            "team_name_taken",
        ),
        (
            json!({ "name": "b", "color": "red", "members": [1, 1] }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "duplicate_team_member",
        ),
        (
            json!({ "name": "b", "color": "red", "members": [2, 9, 0] }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "team_member_not_registered",
        ),
        (
            json!({ "name": "  ", "color": "red", "members": [] }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_team_name",
        ),
    ];
    for (body, status, code) in refusals {
        let (got, error) = server.admin("POST", "/teams", Some(body.clone())).await;
        assert_eq!(
            (got, error["code"].as_str()),
            (status, Some(code)),
            "{body}"
        );
        if code == "team_member_not_registered" {
            assert_eq!(error["params"]["sysids"], json!([0, 9]));
        }
    }
    let (status, _) = server
        .admin(
            "PUT",
            &format!("/teams/{alpha}"),
            Some(json!({ "name": "alpha", "color": "red", "members": [3, 3] })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let teams = server.registry.teams();
    let only = teams.values().next().unwrap();
    assert_eq!(
        (teams.len(), only.name.as_str(), only.members.len()),
        (1, "Alpha", 1)
    );
    assert_eq!(server.audited("fleet.team.create").await.len(), 1);
    assert!(server.audited("fleet.team.update").await.is_empty());
    let (status, _) = server
        .admin(
            "PUT",
            "/teams/not-a-team",
            Some(json!({ "name": "x", "color": "red", "members": [] })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn readiness_follows_vehicles_and_teams() {
    use ReadinessStatus::{NotReady, Ready, Unknown};
    let server = server().await;
    let alpha = server.team("Alpha", &[1, 2]).await;
    server.judge(&[(1, Ready), (2, Ready)]);
    let all = server.readiness_when("", 0, "ready").await;
    let unassigned: Vec<&Value> = all["unassigned"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| &v["sysid"])
        .collect();
    assert_eq!(unassigned, [&json!(3), &json!(4)]);
    assert_eq!(
        all["unassigned"][0]["status"], "unknown",
        "never judged is not ready"
    );
    assert_eq!(all["unassigned"][0]["judged"], false);

    server.judge(&[(1, Ready), (2, Unknown)]);
    server.readiness_when("", 0, "unknown").await;
    server.judge(&[(1, NotReady), (2, Unknown)]);
    let failing = server
        .readiness_when(&format!("?team={alpha}"), 0, "not_ready")
        .await;
    assert_eq!(failing["teams"].as_array().unwrap().len(), 1);
    assert_eq!(failing["unassigned"], json!([]));
    assert_eq!(
        failing["teams"][0]["vehicles"][0]["failed"],
        json!(["battery"])
    );

    server
        .admin(
            "PUT",
            &format!("/teams/{alpha}"),
            Some(json!({ "name": "Alpha", "color": "red", "members": [] })),
        )
        .await;
    server.readiness_when("", 0, "empty").await;

    let (status, error) = server
        .call(
            "GET",
            "/readiness?team=00000000-0000-4000-8000-000000000000",
            OPERATOR,
            None,
        )
        .await;
    assert_eq!(
        (status, &error["code"]),
        (StatusCode::NOT_FOUND, &json!("team_not_found"))
    );
}
