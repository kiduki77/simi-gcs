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

#[expect(dead_code, reason = "only the schemas are read")]
mod accounts {
    #[derive(utoipa::ToSchema)]
    pub struct FieldError {
        pub field: String,
    }

    #[derive(utoipa::ToSchema)]
    pub struct Moment {
        pub unix_ms: i64,
    }

    #[utoipa::path(get, path = "/field-error", responses((status = 200, body = FieldError)))]
    pub async fn field_error() -> axum::http::StatusCode {
        axum::http::StatusCode::OK
    }

    #[utoipa::path(get, path = "/moment", responses((status = 200, body = Moment)))]
    pub async fn moment() -> axum::http::StatusCode {
        axum::http::StatusCode::OK
    }
}

#[expect(dead_code, reason = "only the schemas are read")]
mod settings {
    #[derive(utoipa::ToSchema)]
    pub struct FieldError {
        pub key: String,
        pub reason: String,
    }

    #[derive(utoipa::ToSchema)]
    pub struct Moment {
        pub unix_ms: i64,
    }

    #[utoipa::path(get, path = "/field-error", responses((status = 200, body = FieldError)))]
    pub async fn field_error() -> axum::http::StatusCode {
        axum::http::StatusCode::OK
    }

    #[utoipa::path(get, path = "/moment", responses((status = 200, body = Moment)))]
    pub async fn moment() -> axum::http::StatusCode {
        axum::http::StatusCode::OK
    }
}

async fn assemble(accounts: Routes, settings: Routes) -> serde_json::Value {
    let base = common::test_api(|_| Routes::new()).await;
    let ctx = ApiContext::new(base.store.clone(), base.auth.clone());
    let (_, openapi) = Api::new(ctx)
        .nest("/api/accounts/v1", accounts)
        .nest("/api/settings/v1", settings)
        .into_parts();
    serde_json::to_value(&openapi).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[should_panic(
    expected = "schema \"FieldError\" has two different definitions, from GET /api/accounts/v1/field-error and from GET /api/settings/v1/field-error"
)]
async fn two_domains_cannot_define_one_schema_name_differently() {
    assemble(
        Routes::new().route(simi_http::handler!(accounts::field_error), READ),
        Routes::new().route(simi_http::handler!(settings::field_error), READ),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_domains_may_share_an_identical_schema() {
    let doc = assemble(
        Routes::new().route(simi_http::handler!(accounts::moment), READ),
        Routes::new().route(simi_http::handler!(settings::moment), READ),
    )
    .await;
    assert_eq!(
        doc["components"]["schemas"]["Moment"]["required"],
        serde_json::json!(["unix_ms"])
    );
}
