//! The middleware every registered route runs in: Origin, then auth, then
//! audit, then the handler. Any error response leaves as an envelope.

use std::sync::Arc;

use axum::extract::{FromRequestParts, RawPathParams, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::ApiContext;
use crate::audit::{self, AuditResult, AuditRow};
use crate::auth::{Actor, authorize};
use crate::error::{ApiError, HttpError, envelope_stray_error};
use crate::origin::{is_websocket_upgrade, origin_allowed};
use crate::route::{Audit, EventKind, OnAuditFailure, RouteSpec};
use crate::ws::{self, SessionWatch};

pub(crate) struct Gate {
    pub(crate) spec: RouteSpec,
    pub(crate) ctx: ApiContext,
}

pub(crate) async fn gate(State(gate): State<Arc<Gate>>, request: Request, next: Next) -> Response {
    envelope_stray_error(admit(&gate, request, next).await)
}

async fn admit(gate: &Gate, mut request: Request, next: Next) -> Response {
    if !origin_allowed(request.method(), request.headers()) {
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
        Audit::NotAudited(_) => next.run(request).await,
        Audit::Audited(kind) => audited(gate, kind, actor.as_ref(), request, next).await,
    }
}

async fn refuse(request: Request, error: ApiError) -> Response {
    if is_websocket_upgrade(request.headers()) {
        ws::refuse(request, error).await
    } else {
        error.into_response()
    }
}

async fn audited(
    gate: &Gate,
    kind: EventKind,
    actor: Option<&Actor>,
    request: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = request.into_parts();
    let row = AuditRow {
        actor: Actor::audit_name(actor),
        kind: kind.name(),
        target: parts.uri.path().to_owned(),
        params_json: path_params_json(&mut parts).await,
    };
    let request = Request::from_parts(parts, body);
    let store = &gate.ctx.store;
    let opened = audit::open(store, row);
    match kind.on_audit_failure() {
        OnAuditFailure::Refuse => {
            let id = match opened.await {
                Ok(id) => id,
                Err(error) => {
                    tracing::error!(kind = kind.name(), %error, "audit row not written, write refused");
                    return ApiError::from(HttpError::AuditUnavailable).into_response();
                }
            };
            let response = next.run(request).await;
            audit::close(store, id, AuditResult::of(response.status()));
            response
        }
        OnAuditFailure::Proceed => {
            let response = next.run(request).await;
            let result = AuditResult::of(response.status());
            let store = store.clone();
            tokio::spawn(async move {
                match opened.await {
                    Ok(id) => audit::close(&store, id, result),
                    Err(error) => {
                        tracing::error!(kind = kind.name(), %error, "audit row not written, command ran");
                    }
                }
            });
            response
        }
    }
}

async fn path_params_json(parts: &mut axum::http::request::Parts) -> String {
    let params = match RawPathParams::from_request_parts(parts, &()).await {
        Ok(params) => params
            .iter()
            .map(|(name, value)| (name.to_owned(), serde_json::Value::from(value)))
            .collect(),
        Err(_) => serde_json::Map::new(),
    };
    serde_json::Value::Object(params).to_string()
}
