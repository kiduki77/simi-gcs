//! Assembly: domain [`Routes`] in, one axum router and one OpenAPI document
//! out. Every route is wrapped in the gate here, so a domain cannot ship a
//! route that skips Origin, auth, or audit.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::IntoResponse;
use axum::routing::{MethodRouter, get_service};
use tower_service::Service;
use utoipa::openapi::path::Operation;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, Http, HttpAuthScheme, SecurityScheme};
use utoipa::openapi::{
    Components, Content, OpenApi, Ref, RefOr, Response, Schema, SecurityRequirement,
};
use utoipa::{PartialSchema, ToSchema};

use crate::ApiContext;
use crate::auth::SESSION_COOKIE;
use crate::error::{ApiError, ErrorEnvelope, HttpError, envelope_stray_error};
use crate::gate::{Gate, gate};
use crate::route::{Auth, Entry, RouteInfo, Routes};

const SESSION_SCHEME: &str = "session";
const SERVICE_TOKEN_SCHEME: &str = "service_token";

/// Everything the binary serves. API routes come in through [`Api::nest`]
/// and an app's built files through [`Api::static_files`]. Nothing else
/// should be added to the router [`Api::into_parts`] returns, since a route
/// added there skips the gate.
pub struct Api {
    ctx: ApiContext,
    entries: Vec<Entry<()>>,
    files: Vec<(&'static str, MethodRouter)>,
}

impl Api {
    pub fn new(ctx: ApiContext) -> Api {
        Api {
            ctx,
            entries: Vec::new(),
            files: Vec::new(),
        }
    }

    /// Mounts a domain's routes under `prefix`, such as `/api/ops/v1`.
    ///
    /// # Panics
    ///
    /// When `prefix` does not start with `/` or ends with `/`, or a method
    /// and path are already mounted.
    pub fn nest(mut self, prefix: &'static str, routes: Routes) -> Api {
        assert_prefix(prefix);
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

    /// Serves an app's built files under `prefix`, such as `/gcs`. Only GET
    /// and HEAD reach `files`, with no auth or audit. An error status it
    /// answers leaves as an envelope.
    ///
    /// # Panics
    ///
    /// When `prefix` does not start with `/` or ends with `/`.
    pub fn static_files<T>(mut self, prefix: &'static str, files: T) -> Api
    where
        T: Service<Request, Error = Infallible> + Clone + Send + Sync + 'static,
        T::Response: IntoResponse + 'static,
        T::Future: Send + 'static,
    {
        assert_prefix(prefix);
        self.files.push((prefix, get_service(files)));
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
    ///
    /// # Panics
    ///
    /// When two routes name different schemas with the same name. The
    /// generated clients would otherwise carry only the last one.
    pub fn into_parts(self) -> (Router, OpenApi) {
        let mut router = Router::new();
        let mut openapi = OpenApi::default();
        let mut schemas = Schemas::default();
        for entry in self.entries {
            let source = format!("{} {}", entry.method, entry.path);
            for (name, schema) in entry.schemas {
                schemas.add(name, schema, &source);
            }
            let gated = entry.router.layer(from_fn_with_state(
                Arc::new(Gate {
                    method: entry.method,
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
        }
        for (prefix, files) in self.files {
            router = router.nest_service(prefix, files.layer(map_response(envelope_stray)));
        }
        let router = router.fallback(not_found);
        schemas.add(
            ErrorEnvelope::name().into_owned(),
            ErrorEnvelope::schema(),
            "simi-http",
        );
        let mut components = Components::new();
        components.schemas = schemas.into_map();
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

/// Each schema name with its definition and the first source that named it.
#[derive(Default)]
struct Schemas(BTreeMap<String, (RefOr<Schema>, String)>);

impl Schemas {
    /// A repeated name passes only with an identical definition, as for a
    /// type several domains share.
    fn add(&mut self, name: String, schema: RefOr<Schema>, source: &str) {
        match self.0.get(&name) {
            None => {
                self.0.insert(name, (schema, source.to_owned()));
            }
            Some((existing, _)) if *existing == schema => {}
            Some((_, first)) => panic!(
                "schema {name:?} has two different definitions, from {first} and from {source}; rename one of the types"
            ),
        }
    }

    fn into_map(self) -> BTreeMap<String, RefOr<Schema>> {
        self.0
            .into_iter()
            .map(|(name, (schema, _))| (name, schema))
            .collect()
    }
}

fn assert_prefix(prefix: &str) {
    assert!(
        prefix.starts_with('/') && !prefix.ends_with('/'),
        "prefix {prefix:?} must start with '/' and not end with '/'"
    );
}

async fn not_found() -> ApiError {
    HttpError::Status(StatusCode::NOT_FOUND).into()
}

async fn envelope_stray(response: axum::response::Response) -> axum::response::Response {
    envelope_stray_error(response)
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
        Auth::Session(_) | Auth::OwnAccount => Some(vec![SecurityRequirement::new(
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
