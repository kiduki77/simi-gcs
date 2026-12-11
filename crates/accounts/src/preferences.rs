//! The caller's own language, theme, basemap layer, and map start location
//! under `/api/auth/v1/me/preferences`. They belong to the account, so every
//! PC the operator logs in from shows the same values.

use axum::Json;
use axum::extract::State;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use utoipa::ToSchema;

use crate::Accounts;
use crate::error::AuthError;

const PREFERENCES: EventKind = EventKind::setting("accounts.preferences");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UiLanguage {
    Ko,
    En,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UiTheme {
    Dark,
    Light,
}

/// The layer the map opens with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PreferredBasemap {
    Base,
    Satellite,
}

/// WGS84 degrees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StartLocation {
    pub lat: f64,
    pub lon: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct UserPreferences {
    pub language: UiLanguage,
    pub theme: UiTheme,
    pub basemap: PreferredBasemap,
    pub start_location: Option<StartLocation>,
}

pub(crate) fn routes(routes: Routes<Accounts>) -> Routes<Accounts> {
    routes
        .route(
            simi_http::handler!(get_preferences),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(patch_preferences),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::Audited(PREFERENCES),
                assistant: AssistantClass::Forbidden,
            },
        )
}

#[utoipa::path(get, path = "/me/preferences", responses((status = 200, body = UserPreferences)))]
async fn get_preferences(
    State(_accounts): State<Accounts>,
    _actor: Actor,
) -> Result<Json<UserPreferences>, AuthError> {
    todo!("G3-03: read the caller's preferences")
}

#[utoipa::path(patch, path = "/me/preferences", responses((status = 200, body = UserPreferences)))]
async fn patch_preferences(
    State(_accounts): State<Accounts>,
    _actor: Actor,
) -> Result<Json<UserPreferences>, AuthError> {
    todo!("G3-03: merge the named fields into the caller's preferences")
}
