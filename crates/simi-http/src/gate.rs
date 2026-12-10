//! The middleware every registered route runs in: method, then Origin, then
//! auth, then audit, then the handler. Any error response leaves as an
//! envelope, and a handler that panics answers 500 `internal_error`.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{FromRequestParts, RawPathParams, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::FutureExt;

use crate::ApiContext;
use crate::audit::{self, AuditCloser, AuditOutcome, AuditResult, AuditRow, Handover};
use crate::auth::{Actor, authorize};
use crate::error::{ApiError, HttpError, envelope_stray_error};
use crate::origin::{is_websocket_upgrade, origin_allowed};
use crate::route::{Audit, EventKind, OnAuditFailure, RouteSpec};
use crate::ws::{self, SessionWatch};

/// Far above any flight command. A bigger body is refused before it is audited.
const AUDITED_BODY_LIMIT: usize = 64 * 1024;

pub(crate) struct Gate {
    /// The method the route's `#[utoipa::path]` declares.
    pub(crate) method: Method,
    pub(crate) spec: RouteSpec,
    pub(crate) ctx: ApiContext,
}

pub(crate) async fn gate(State(gate): State<Arc<Gate>>, request: Request, next: Next) -> Response {
    envelope_stray_error(admit(&gate, request, next).await)
}

async fn admit(gate: &Gate, mut request: Request, next: Next) -> Response {
    // axum sends a method no route on this path declares to the fallback of
    // whichever route it merged last, so the gate it meets may be another
    // route's. It must not authenticate or audit under that route's spec.
    if !declared(&gate.method, request.method()) {
        return status(StatusCode::METHOD_NOT_ALLOWED);
    }
    if !origin_allowed(&request) {
        return refuse(request, HttpError::OriginMismatch.into()).await;
    }
    let actor = match authorize(gate.spec.auth, &gate.ctx.authenticator, request.headers()).await {
        Ok(actor) => actor,
        Err(error) => return refuse(request, error).await,
    };
    if let Some(actor) = &actor {
        request.extensions_mut().insert(actor.clone());
        request
            .extensions_mut()
            .insert(SessionWatch(Arc::clone(&gate.ctx.authenticator)));
    }
    match gate.spec.audit {
        Audit::NotAudited(_) => run(next, request).await.unwrap_or_else(panicked),
        Audit::Audited(kind) => audited(gate, kind, actor.as_ref(), request, next).await,
    }
}

fn declared(route: &Method, request: &Method) -> bool {
    request == route || (*route == Method::GET && *request == Method::HEAD)
}

fn status(status: StatusCode) -> Response {
    ApiError::from(HttpError::Status(status)).into_response()
}

/// The handler's response, or `None` when it panicked.
async fn run(next: Next, request: Request) -> Option<Response> {
    AssertUnwindSafe(next.run(request))
        .catch_unwind()
        .await
        .ok()
}

fn panicked() -> Response {
    tracing::error!("handler panicked");
    status(StatusCode::INTERNAL_SERVER_ERROR)
}

async fn refuse(request: Request, error: ApiError) -> Response {
    if is_websocket_upgrade(request.headers()) {
        ws::refuse(request, error).await
    } else {
        error.into_response()
    }
}

/// A handler that panicked leaves its row at `result_unknown`, since it may
/// have changed something before it did. A handler that took the
/// [`AuditCloser`] closes the row itself.
async fn audited(
    gate: &Gate,
    kind: EventKind,
    actor: Option<&Actor>,
    request: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = request.into_parts();
    let mut params = path_params(&mut parts).await;
    let body = if kind.audits_body() {
        let Ok(bytes) = axum::body::to_bytes(body, AUDITED_BODY_LIMIT).await else {
            return status(StatusCode::PAYLOAD_TOO_LARGE);
        };
        if let Ok(object @ serde_json::Value::Object(_)) = serde_json::from_slice(&bytes) {
            params.insert("body".to_owned(), object);
        }
        Body::from(bytes)
    } else {
        body
    };
    let row = AuditRow {
        actor: Actor::audit_name(actor),
        kind: kind.name(),
        target: parts.uri.path().to_owned(),
        params_json: serde_json::Value::Object(params).to_string(),
    };
    let store = &gate.ctx.store;
    let hand_over = |parts: &mut axum::http::request::Parts, opened: audit::Opened| {
        let handover = Handover::new(AuditCloser::new(store.clone(), kind.name(), opened));
        parts.extensions.insert(handover.clone());
        handover
    };
    match kind.on_audit_failure() {
        OnAuditFailure::Refuse => {
            let id = match audit::open(store, row, kind.durability()).await {
                Ok(id) => id,
                Err(error) => {
                    tracing::error!(kind = kind.name(), %error, "audit row not written, write refused");
                    return ApiError::from(HttpError::AuditUnavailable).into_response();
                }
            };
            let handover = hand_over(&mut parts, Box::pin(std::future::ready(Ok(id))));
            let request = Request::from_parts(parts, body);
            let response = run(next, request).await;
            if handover.take().is_none() {
                return response.unwrap_or_else(panicked);
            }
            let Some(mut response) = response else {
                return panicked();
            };
            let outcome = response.extensions_mut().remove::<AuditOutcome>();
            audit::close(store, id, AuditResult::of(response.status()), outcome);
            response
        }
        OnAuditFailure::Proceed => {
            let handover = hand_over(
                &mut parts,
                Box::pin(audit::open(store, row, kind.durability())),
            );
            let request = Request::from_parts(parts, body);
            let mut response = run(next, request).await;
            let Some(AuditCloser { opened, .. }) = handover.take() else {
                return response.unwrap_or_else(panicked);
            };
            let closing = response.as_mut().map(|response| {
                let outcome = response.extensions_mut().remove::<AuditOutcome>();
                (AuditResult::of(response.status()), outcome)
            });
            let store = store.clone();
            tokio::spawn(async move {
                match opened.await {
                    Ok(id) => {
                        if let Some((result, outcome)) = closing {
                            audit::close(&store, id, result, outcome);
                        }
                    }
                    Err(error) => {
                        tracing::error!(kind = kind.name(), %error, "audit row not written, command ran");
                    }
                }
            });
            response.unwrap_or_else(panicked)
        }
    }
}

async fn path_params(
    parts: &mut axum::http::request::Parts,
) -> serde_json::Map<String, serde_json::Value> {
    match RawPathParams::from_request_parts(parts, &()).await {
        Ok(params) => params
            .iter()
            .map(|(name, value)| (name.to_owned(), serde_json::Value::from(value)))
            .collect(),
        Err(_) => serde_json::Map::new(),
    }
}
