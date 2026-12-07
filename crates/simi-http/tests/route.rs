mod common;

use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use simi_http::{
    Api, ApiContext, AssistantClass, Audit, Auth, EventKind, Role, RouteInfo, RouteSpec, Routes,
    Scope,
};

/// Also checks that `Routes::route` refuses a hand-built router, which could
/// route methods the OpenAPI operation does not declare.
#[test]
fn route_requires_audit_and_class() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}

#[utoipa::path(get, path = "/vehicles/{sysid}", params(("sysid" = u8, Path)), responses((status = 200, body = String)))]
async fn vehicle() -> &'static str {
    "{}"
}

#[utoipa::path(delete, path = "/vehicles/{sysid}", params(("sysid" = u8, Path)))]
async fn forget_vehicle() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[utoipa::path(post, path = "/attach")]
async fn attach() -> StatusCode {
    StatusCode::NO_CONTENT
}

const READ: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Operator),
    audit: Audit::NotAudited("read only"),
    assistant: AssistantClass::Read,
};
const FORGET: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Admin),
    audit: Audit::Audited(EventKind::setting("fleet.vehicle.forget")),
    assistant: AssistantClass::Proposal,
};
const ATTACH: RouteSpec = RouteSpec {
    auth: Auth::ServiceToken(Scope::SimAttach),
    audit: Audit::Audited(EventKind::setting("sim.attach")),
    assistant: AssistantClass::Forbidden,
};

#[test]
#[should_panic(expected = "the assistant may not call it as Read")]
fn a_write_cannot_be_an_assistant_read() {
    let _ = Routes::<()>::new().route(simi_http::handler!(forget_vehicle), READ);
}

#[tokio::test(flavor = "multi_thread")]
async fn domains_mount_into_one_router_and_one_openapi_document() {
    let base = common::test_api(|_| Routes::new()).await;
    let ctx = ApiContext::new(base.store.clone(), base.auth.clone());
    let ops = Routes::new()
        .route(simi_http::handler!(vehicle), READ)
        .route(simi_http::handler!(forget_vehicle), FORGET);
    let sim = Routes::new().route(simi_http::handler!(attach), ATTACH);
    let api = Api::new(ctx)
        .nest("/api/ops/v1", ops)
        .nest("/api/sim/v1", sim);

    let listed: Vec<RouteInfo> = api.routes().collect();
    let info = |method, path: &str, spec: RouteSpec| RouteInfo {
        method,
        path: path.to_owned(),
        auth: spec.auth,
        audit: spec.audit,
        assistant: spec.assistant,
    };
    assert_eq!(
        listed,
        [
            info(Method::GET, "/api/ops/v1/vehicles/{sysid}", READ),
            info(Method::DELETE, "/api/ops/v1/vehicles/{sysid}", FORGET),
            info(Method::POST, "/api/sim/v1/attach", ATTACH),
        ]
    );

    let (router, openapi) = api.into_parts();
    let read = common::request("GET", "/api/ops/v1/vehicles/3")
        .header("x-test-actor", "operator")
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(common::send(&router, read).await.0, StatusCode::OK);

    let doc = serde_json::to_value(&openapi).unwrap();
    let vehicle = &doc["paths"]["/api/ops/v1/vehicles/{sysid}"];
    assert!(
        vehicle["delete"].is_object(),
        "DELETE documented on the same path"
    );
    let get = &vehicle["get"];
    assert_eq!(get["parameters"][0]["name"], "sysid");
    for range in ["4XX", "5XX"] {
        assert_eq!(
            get["responses"][range]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/ErrorEnvelope",
            "{range} is the envelope"
        );
    }
    assert_eq!(get["security"], serde_json::json!([{"session": []}]));
    assert_eq!(
        doc["paths"]["/api/sim/v1/attach"]["post"]["security"],
        serde_json::json!([{"service_token": []}])
    );
    assert_eq!(
        doc["components"]["schemas"]["ErrorEnvelope"]["required"],
        serde_json::json!(["code", "status", "params"])
    );
    assert_eq!(
        doc["components"]["securitySchemes"]["session"],
        serde_json::json!({"type": "apiKey", "in": "cookie", "name": "simi_session"})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn static_files_serve_reads_and_answer_errors_as_envelopes() {
    let base = common::test_api(|_| Routes::new()).await;
    let ctx = ApiContext::new(base.store.clone(), base.auth.clone());
    let files = tower::service_fn(|request: axum::extract::Request| async move {
        let response = if request.uri().path() == "/app.js" {
            (StatusCode::OK, "app").into_response()
        } else {
            StatusCode::NOT_FOUND.into_response()
        };
        Ok::<_, std::convert::Infallible>(response)
    });
    let (router, _) = Api::new(ctx).static_files("/gcs", files).into_parts();

    let empty = |method: &str, path: &str| {
        common::request(method, path)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let (status, body) = common::send(&router, empty("GET", "/gcs/app.js")).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, b"app".as_slice())
    );
    for (method, path, status, code) in [
        ("GET", "/gcs/missing.js", StatusCode::NOT_FOUND, "not_found"),
        (
            "POST",
            "/gcs/app.js",
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
        ),
    ] {
        let (got, body) = common::send(&router, empty(method, path)).await;
        assert_eq!(
            (got, common::envelope(&body).code.as_str()),
            (status, code),
            "{method} {path}"
        );
    }
}
