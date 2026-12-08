//! `/api/ops/v1/alerts` (spec OPS-11): the standing alerts, and acknowledging one.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Map, Value};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes,
};
use utoipa::ToSchema;

use super::{Alert, AlertId, AlertKind, AlertParam, Alerts, Severity, UnknownAlert};
use crate::http::{Moment, Reader};

const ACKNOWLEDGE: EventKind = EventKind::setting("ops.alert.acknowledge");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlertKindName {
    IdentityConflict,
    LinkLoss,
    LowBattery,
    GpsLoss,
    SourceFallback,
    DeviceIdentity,
}

impl From<AlertKind> for AlertKindName {
    fn from(kind: AlertKind) -> Self {
        match kind {
            AlertKind::IdentityConflict => Self::IdentityConflict,
            AlertKind::LinkLoss => Self::LinkLoss,
            AlertKind::LowBattery => Self::LowBattery,
            AlertKind::GpsLoss => Self::GpsLoss,
            AlertKind::SourceFallback => Self::SourceFallback,
            AlertKind::DeviceIdentity => Self::DeviceIdentity,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SeverityName {
    Critical,
    Warning,
}

impl From<Severity> for SeverityName {
    fn from(severity: Severity) -> Self {
        match severity {
            Severity::Critical => Self::Critical,
            Severity::Warning => Self::Warning,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AcknowledgementView {
    pub by: String,
    pub at: Moment,
}

/// One standing alert. It stays listed until its condition clears, acknowledged or not.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AlertView {
    pub id: u64,
    pub sysid: u8,
    pub kind: AlertKindName,
    pub severity: SeverityName,
    /// Which case of `kind`, for the screen's message.
    pub detail_code: String,
    /// The message's arguments as they were when the alert rose.
    #[schema(value_type = Object)]
    pub params: Map<String, Value>,
    pub raised: Moment,
    /// The first acknowledgement. `null` until someone acknowledges.
    pub acknowledged: Option<AcknowledgementView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AlertListView {
    pub server_time: Moment,
    /// Critical first, then by vehicle and kind.
    pub alerts: Vec<AlertView>,
}

impl Reader {
    pub fn alert(&self, alert: &Alert) -> AlertView {
        AlertView {
            id: alert.id.get(),
            sysid: alert.sysid.get(),
            kind: alert.kind.into(),
            severity: alert.severity.into(),
            detail_code: alert.detail_code.to_owned(),
            params: alert
                .params
                .iter()
                .map(|(name, value)| {
                    let value = match value {
                        AlertParam::Number(number) => Value::from(*number),
                        AlertParam::Text(text) => Value::from(text.as_str()),
                    };
                    ((*name).to_owned(), value)
                })
                .collect(),
            raised: self.moment(alert.raised),
            acknowledged: alert
                .acknowledged
                .as_ref()
                .map(|ack| AcknowledgementView {
                    by: ack.by.clone(),
                    at: self.moment(ack.at),
                }),
        }
    }

    /// Critical alerts first; within a severity, by vehicle and kind.
    pub fn alerts(&self, alerts: &[Alert]) -> Vec<AlertView> {
        let mut sorted: Vec<&Alert> = alerts.iter().collect();
        sorted.sort_by_key(|alert| (alert.severity, alert.sysid, alert.kind));
        sorted.into_iter().map(|alert| self.alert(alert)).collect()
    }
}

impl DomainError for UnknownAlert {
    fn code(&self) -> &'static str {
        "unknown_alert"
    }

    fn status(&self) -> StatusCode {
        StatusCode::NOT_FOUND
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        params.insert("id".to_owned(), self.0.get().into());
        params
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl IntoResponse for UnknownAlert {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

#[derive(Clone)]
struct AlertApi {
    alerts: Alerts,
    reader: Reader,
}

/// `GET /alerts` and `POST /alerts/{id}/ack`, for `/api/ops/v1`.
pub fn routes(alerts: Alerts, reader: Reader) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(list_alerts),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(acknowledge_alert),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::Audited(ACKNOWLEDGE),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(AlertApi { alerts, reader })
}

/// Every standing alert.
#[utoipa::path(get, path = "/alerts", responses((status = 200, body = AlertListView)))]
async fn list_alerts(State(api): State<AlertApi>) -> Json<AlertListView> {
    let now = api.reader.now();
    Json(AlertListView {
        server_time: api.reader.moment(now),
        alerts: api.reader.alerts(&api.alerts.list()),
    })
}

/// Records that the caller saw the alert. The alert stays until its condition clears; a second
/// acknowledgement keeps the first. 404 `unknown_alert` once the condition cleared.
#[utoipa::path(
    post,
    path = "/alerts/{id}/ack",
    params(("id" = u64, Path)),
    responses((status = 200, body = AlertView))
)]
async fn acknowledge_alert(
    actor: Actor,
    State(api): State<AlertApi>,
    Path(id): Path<u64>,
) -> Result<Json<AlertView>, UnknownAlert> {
    let by = match &actor {
        Actor::User { username, .. } => username.clone(),
        Actor::Service { name, .. } => name.clone(),
    };
    let alert = api.alerts.acknowledge(AlertId::new(id), &by)?;
    Ok(Json(api.reader.alert(&alert)))
}
