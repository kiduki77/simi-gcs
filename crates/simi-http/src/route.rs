use axum::http::Method;
use axum::routing::{MethodFilter, MethodRouter};
use simi_store::Durability;
use utoipa::openapi::path::{Operation, PathItem};
use utoipa::openapi::schema::Schema;
use utoipa::openapi::{HttpMethod, RefOr};
use utoipa_axum::router::UtoipaMethodRouter;

use crate::auth::{Role, Scope};

/// What every route must declare besides its handler. There is no `Default`
/// and no constructor, so a literal that leaves out a field does not compile.
///
/// ```compile_fail,E0063
/// use simi_http::{AssistantClass, Auth, Role, RouteSpec};
/// let _ = RouteSpec { auth: Auth::Session(Role::Operator), assistant: AssistantClass::Read };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteSpec {
    pub auth: Auth,
    pub audit: Audit,
    pub assistant: AssistantClass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    Public,
    /// A logged-in user with at least this role. A user who must change
    /// their password first is refused (403 `password_change_required`).
    Session(Role),
    /// Any logged-in user, including one who must change their password
    /// first. Only for the routes that user still needs: who am I, change
    /// my password, log out.
    OwnAccount,
    /// A service token with this scope.
    ServiceToken(Scope),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audit {
    /// Each request writes an `audit_events` row before the handler runs and
    /// sets its result after.
    Audited(EventKind),
    /// Why this route leaves no audit row, such as "read only".
    NotAudited(&'static str),
}

/// The `kind` column of an audit row, and what to do when the row cannot be
/// written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventKind {
    name: &'static str,
    on_audit_failure: OnAuditFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnAuditFailure {
    /// Answer 503 `audit_unavailable` without running the handler.
    Refuse,
    /// Run the handler anyway. A flight command must not wait on the disk.
    Proceed,
}

impl EventKind {
    /// A change to settings, registries, or accounts. It does not run unless
    /// its audit row is written first.
    pub const fn setting(name: &'static str) -> EventKind {
        EventKind::new(name, OnAuditFailure::Refuse)
    }

    /// A command to a vehicle. It runs whether or not its audit row can be
    /// written, and never waits for the write.
    pub const fn flight_command(name: &'static str) -> EventKind {
        EventKind::new(name, OnAuditFailure::Proceed)
    }

    pub const fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) const fn on_audit_failure(&self) -> OnAuditFailure {
        self.on_audit_failure
    }

    /// A flight command's row also carries its JSON body: what was asked matters as much as who
    /// asked. Command bodies hold no secrets; settings bodies may, so theirs stay out.
    pub(crate) const fn audits_body(&self) -> bool {
        matches!(self.on_audit_failure, OnAuditFailure::Proceed)
    }

    /// A setting's first phase must survive a power cut, since the change
    /// runs only once it is written. A flight command never waits for it.
    pub(crate) const fn durability(&self) -> Durability {
        match self.on_audit_failure {
            OnAuditFailure::Refuse => Durability::Critical,
            OnAuditFailure::Proceed => Durability::Normal,
        }
    }

    const fn new(name: &'static str, on_audit_failure: OnAuditFailure) -> EventKind {
        let bytes = name.as_bytes();
        assert!(!bytes.is_empty(), "event kind must not be empty");
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            assert!(
                b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.',
                "event kind must be lowercase words joined by '.' or '_'"
            );
            i += 1;
        }
        EventKind {
            name,
            on_audit_failure,
        }
    }
}

/// How the assistant (G7-02) may use a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantClass {
    /// Called directly as a tool. Only GET and HEAD routes may be `Read`.
    Read,
    /// `Read`, but only with the path or query parameter `param` set to one of `values`. For a
    /// route whose parameter picks what it reads, so a value added later is not offered unless
    /// it is listed here.
    ReadWithin {
        param: &'static str,
        values: &'static [&'static str],
    },
    /// Offered to the user as an approval card; runs only once approved.
    Proposal,
    /// Not offered to the assistant at all.
    Forbidden,
}

/// One registered route as the assembly sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteInfo {
    pub method: Method,
    /// The full path, prefix included, in axum and OpenAPI syntax
    /// (`/api/ops/v1/vehicles/{sysid}`).
    pub path: String,
    pub auth: Auth,
    pub audit: Audit,
    pub assistant: AssistantClass,
}

/// One handler and the method, path, and OpenAPI operation its
/// `#[utoipa::path]` declares. Made only by [`handler!`](crate::handler),
/// which routes the declared method and nothing else to the function.
pub struct Handler<S> {
    method: Method,
    openapi_method: HttpMethod,
    path: String,
    operation: Operation,
    schemas: Vec<(String, RefOr<Schema>)>,
    router: MethodRouter<S>,
}

impl<S: Clone + Send + Sync + 'static> Handler<S> {
    /// Used by [`handler!`](crate::handler). The router `utoipa_axum`
    /// built is dropped, so the only method routed is the one documented.
    ///
    /// # Panics
    ///
    /// When `doc` has more or fewer than one method and path, or the path
    /// does not start with `/`. These are mistakes in code, so any test that
    /// builds the routes finds them.
    #[doc(hidden)]
    pub fn __new<H, T>(doc: UtoipaMethodRouter<S>, handler: H) -> Handler<S>
    where
        H: axum::handler::Handler<T, S>,
        T: 'static,
    {
        let (schemas, paths, _) = doc;
        let mut items = paths.paths.into_iter();
        let (Some((path, item)), None) = (items.next(), items.next()) else {
            panic!("handler! takes exactly one function carrying #[utoipa::path]");
        };
        let (method, openapi_method, operation) = only_operation(&path, item);
        assert!(
            path.starts_with('/'),
            "route path {path:?} must start with '/'"
        );
        let filter = MethodFilter::try_from(method.clone())
            .unwrap_or_else(|_| panic!("{method} {path}: axum cannot route this method"));
        Handler {
            method,
            openapi_method,
            path,
            operation,
            schemas,
            router: axum::routing::on(filter, handler),
        }
    }
}

pub(crate) struct Entry<S> {
    pub(crate) method: Method,
    pub(crate) openapi_method: HttpMethod,
    pub(crate) path: String,
    pub(crate) spec: RouteSpec,
    pub(crate) operation: Operation,
    pub(crate) schemas: Vec<(String, RefOr<Schema>)>,
    pub(crate) router: MethodRouter<S>,
}

/// A domain's routes and their OpenAPI fragment. The only way to put a route
/// into the API is [`Routes::route`], which takes a [`RouteSpec`].
pub struct Routes<S = ()> {
    pub(crate) entries: Vec<Entry<S>>,
}

impl<S> Default for Routes<S> {
    fn default() -> Self {
        Routes {
            entries: Vec::new(),
        }
    }
}

impl<S: Clone + Send + Sync + 'static> Routes<S> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one handler, made by [`handler!`](crate::handler) over a
    /// function carrying `#[utoipa::path]`. Its method and path come from
    /// that attribute, the only place they are written. The path is relative
    /// to the prefix [`Api::nest`](crate::Api::nest) gives.
    ///
    /// # Panics
    ///
    /// When a write is marked [`AssistantClass::Read`] or [`AssistantClass::ReadWithin`].
    pub fn route(mut self, handler: Handler<S>, spec: RouteSpec) -> Self {
        let Handler {
            method,
            openapi_method,
            path,
            operation,
            schemas,
            router,
        } = handler;
        assert!(
            !matches!(
                spec.assistant,
                AssistantClass::Read | AssistantClass::ReadWithin { .. }
            ) || method == Method::GET
                || method == Method::HEAD,
            "{method} {path} writes, so the assistant may not call it as Read"
        );
        self.entries.push(Entry {
            method,
            openapi_method,
            path,
            spec,
            operation,
            schemas,
            router,
        });
        self
    }

    /// Supplies the state the handlers extract, like `axum::Router::with_state`.
    pub fn with_state<S2>(self, state: S) -> Routes<S2> {
        Routes {
            entries: self
                .entries
                .into_iter()
                .map(|entry| Entry {
                    method: entry.method,
                    openapi_method: entry.openapi_method,
                    path: entry.path,
                    spec: entry.spec,
                    operation: entry.operation,
                    schemas: entry.schemas,
                    router: entry.router.with_state(state.clone()),
                })
                .collect(),
        }
    }
}

fn only_operation(path: &str, item: PathItem) -> (Method, HttpMethod, Operation) {
    let operations = [
        (Method::GET, HttpMethod::Get, item.get),
        (Method::PUT, HttpMethod::Put, item.put),
        (Method::POST, HttpMethod::Post, item.post),
        (Method::DELETE, HttpMethod::Delete, item.delete),
        (Method::OPTIONS, HttpMethod::Options, item.options),
        (Method::HEAD, HttpMethod::Head, item.head),
        (Method::PATCH, HttpMethod::Patch, item.patch),
        (Method::TRACE, HttpMethod::Trace, item.trace),
    ];
    let mut found = operations
        .into_iter()
        .filter_map(|(method, openapi_method, operation)| {
            Some((method, openapi_method, operation?))
        });
    let (Some(only), None) = (found.next(), found.next()) else {
        panic!("{path}: one RouteSpec covers exactly one method");
    };
    only
}
