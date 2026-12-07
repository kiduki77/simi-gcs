//! Assembly: domain [`Routes`] in, one axum router and one OpenAPI document
//! out. Every route is wrapped in the gate here, so a domain cannot ship a
//! route that skips Origin, auth, or audit.

use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use utoipa::openapi::path::Operation;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, Http, HttpAuthScheme, SecurityScheme};
use utoipa::openapi::{Components, Content, OpenApi, Ref, RefOr, Response, SecurityRequirement};
use utoipa::{PartialSchema, ToSchema};

use crate::ApiContext;
use crate::auth::SESSION_COOKIE;
use crate::error::ErrorEnvelope;
use crate::gate::{Gate, gate};
use crate::route::{Auth, Entry, RouteInfo, Routes};

const SESSION_SCHEME: &str = "session";
const SERVICE_TOKEN_SCHEME: &str = "service_token";

pub struct Api {
    ctx: ApiContext,
    entries: Vec<Entry<()>>,
}

impl Api {
    pub fn new(ctx: ApiContext) -> Api {
        Api {
            ctx,
            entries: Vec::new(),
        }
    }

    /// Mounts a domain's routes under `prefix`, such as `/api/ops/v1`.
    ///
    /// # Panics
    ///
    /// When `prefix` does not start with `/` or ends with `/`, or a method
    /// and path are already mounted.
    pub fn nest(mut self, prefix: &'static str, routes: Routes) -> Api {
        assert!(
            prefix.starts_with('/') && !prefix.ends_with('/'),
            "prefix {prefix:?} must start with '/' and not end with '/'"
        );
        for mut entry in routes.entries {
            entry.path = format!("{prefix}{}", entry.path);
            assert!(
                !self
                    .entries
                    .iter()
                    .any(|e| e.method == entry.method && e.path == entry.path),
                "{} {} is mounted twice",
                entry.method,
                entry.path
            );
            self.entries.push(entry);
        }
        self
    }

    /// Every mounted route with its spec. The assistant's tool list is built
    /// from this.
    pub fn routes(&self) -> impl Iterator<Item = RouteInfo> + '_ {
        self.entries.iter().map(|entry| RouteInfo {
            method: entry.method.clone(),
            path: entry.path.clone(),
            auth: entry.spec.auth,
            audit: entry.spec.audit,
            assistant: entry.spec.assistant,
        })
    }

    /// The router to serve and its OpenAPI document. Set `info` on the
    /// document before publishing it.
    pub fn into_parts(self) -> (Router, OpenApi) {
        let mut router = Router::new();
        let mut openapi = OpenApi::default();
        let mut components = Components::new();
        for entry in self.entries {
            let gated = entry.router.layer(from_fn_with_state(
                Arc::new(Gate {
                    spec: entry.spec,
                    ctx: self.ctx.clone(),
                }),
                gate,
            ));
            router = router.route(&entry.path, gated);
            openapi.paths.add_path_operation(
                &entry.path,
                vec![entry.openapi_method],
                document(entry.operation, entry.spec.auth),
            );
            components.schemas.extend(entry.schemas);
        }
        components
            .schemas
            .insert(ErrorEnvelope::name().into_owned(), ErrorEnvelope::schema());
        components.add_security_scheme(
            SESSION_SCHEME,
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new(SESSION_COOKIE))),
        );
        components.add_security_scheme(
            SERVICE_TOKEN_SCHEME,
            SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
        );
        openapi.components = Some(components);
        (router, openapi)
    }
}

/// Adds the envelope as every operation's 4XX and 5XX response and the
/// security requirement its `Auth` implies.
fn document(mut operation: Operation, auth: Auth) -> Operation {
    let envelope = RefOr::T(
        Response::builder()
            .description("ErrorEnvelope")
            .content(
                "application/json",
                Content::new(Some(Ref::from_schema_name(ErrorEnvelope::name()))),
            )
            .build(),
    );
    for range in ["4XX", "5XX"] {
        operation
            .responses
            .responses
            .entry(range.to_owned())
            .or_insert_with(|| envelope.clone());
    }
    operation.security = match auth {
        Auth::Public => None,
        Auth::Session(_) => Some(vec![SecurityRequirement::new(
            SESSION_SCHEME,
            Vec::<String>::new(),
        )]),
        Auth::ServiceToken(_) => Some(vec![SecurityRequirement::new(
            SERVICE_TOKEN_SCHEME,
            Vec::<String>::new(),
        )]),
    };
    operation
}
