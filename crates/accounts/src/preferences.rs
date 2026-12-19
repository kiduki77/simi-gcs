//! The caller's own language, theme, basemap layer, and map start location
//! under `/api/auth/v1/me/preferences`. They belong to the account, so every
//! PC the operator logs in from shows the same values.
//!
//! A PATCH body is parsed in two stages. Stage 1 ([`PatchBody`]) accepts only
//! a JSON object with known keys and tells an absent key from `null`; any
//! other body is a 422 `validation_error`. Stage 2 ([`PatchBody::parse`])
//! parses each present field into its type and collects every failure. The
//! stored row goes through stage 2 as well, so a field that no longer parses
//! falls back to its default alone.

use axum::extract::State;
use axum::{Extension, Json};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use simi_http::{
    Actor, AssistantClass, Audit, AuditOutcome, Auth, EventKind, Role, RouteSpec, Routes,
};
use simi_store::Durability;
use simi_store::rusqlite::{Connection, OptionalExtension};
use utoipa::ToSchema;

use crate::Accounts;
use crate::error::AuthError;
use crate::routes::SmallJson;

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

/// WGS84 degrees, bounds inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartLocation {
    pub lat: f64,
    pub lon: f64,
}

impl StartLocation {
    fn in_range(&self) -> bool {
        (-90.0..=90.0).contains(&self.lat) && (-180.0..=180.0).contains(&self.lon)
    }
}

/// The caller's preferences. Every key is always present.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct UserPreferences {
    pub language: UiLanguage,
    pub theme: UiTheme,
    pub basemap: PreferredBasemap,
    /// `null` until the operator saves one.
    #[schema(required = true)]
    pub start_location: Option<StartLocation>,
    /// Whether a map image this user attaches may go to an external AI provider (MIS-16). Off
    /// until the user turns it on; the assistant can never turn it on.
    pub external_image_consent: bool,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            language: UiLanguage::Ko,
            theme: UiTheme::Dark,
            basemap: PreferredBasemap::Base,
            start_location: None,
            external_image_consent: false,
        }
    }
}

/// The PATCH body as the API documents it. Only the named keys change. The
/// server parses the body itself, because this type cannot tell an absent
/// `start_location` (kept) from `null` (cleared).
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserPreferencesPatch {
    #[schema(nullable = false)]
    pub language: Option<UiLanguage>,
    #[schema(nullable = false)]
    pub theme: Option<UiTheme>,
    #[schema(nullable = false)]
    pub basemap: Option<PreferredBasemap>,
    /// `null` clears the saved location.
    pub start_location: Option<StartLocation>,
    #[schema(nullable = false)]
    pub external_image_consent: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceField {
    Language,
    Theme,
    Basemap,
    StartLocation,
    ExternalImageConsent,
}

impl PreferenceField {
    const ALL: [PreferenceField; 5] = [
        PreferenceField::Language,
        PreferenceField::Theme,
        PreferenceField::Basemap,
        PreferenceField::StartLocation,
        PreferenceField::ExternalImageConsent,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceErrorCode {
    /// Not one of the field's values, or the wrong shape.
    InvalidValue,
    /// A start location outside the WGS84 bounds.
    OutOfRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PreferenceFieldError {
    pub field: PreferenceField,
    pub code: PreferenceErrorCode,
}

/// The `params` of a 422 `invalid_preferences` envelope, in field order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PreferenceFieldErrors {
    pub errors: Vec<PreferenceFieldError>,
}

/// Stage 1. Each field is `None` when absent and `Some` when present,
/// `null` included.
#[derive(Debug, Deserialize)]
#[serde(try_from = "Map<String, Value>")]
struct PatchBody {
    language: Option<Value>,
    theme: Option<Value>,
    basemap: Option<Value>,
    start_location: Option<Value>,
    external_image_consent: Option<Value>,
}

impl TryFrom<Map<String, Value>> for PatchBody {
    type Error = String;

    fn try_from(mut object: Map<String, Value>) -> Result<Self, String> {
        let body = PatchBody::take(&mut object);
        match object.keys().next() {
            Some(unknown) => Err(format!("unknown field `{unknown}`")),
            None => Ok(body),
        }
    }
}

/// Stage 2. Only the named fields are `Some`; `start_location: Some(None)`
/// clears it.
#[derive(Debug)]
struct PreferencesPatch {
    language: Option<UiLanguage>,
    theme: Option<UiTheme>,
    basemap: Option<PreferredBasemap>,
    start_location: Option<Option<StartLocation>>,
    external_image_consent: Option<bool>,
}

impl PatchBody {
    fn take(object: &mut Map<String, Value>) -> Self {
        PatchBody {
            language: object.remove("language"),
            theme: object.remove("theme"),
            basemap: object.remove("basemap"),
            start_location: object.remove("start_location"),
            external_image_consent: object.remove("external_image_consent"),
        }
    }

    fn named(&self) -> Vec<PreferenceField> {
        let present = [
            self.language.is_some(),
            self.theme.is_some(),
            self.basemap.is_some(),
            self.start_location.is_some(),
            self.external_image_consent.is_some(),
        ];
        PreferenceField::ALL
            .into_iter()
            .zip(present)
            .filter_map(|(field, present)| present.then_some(field))
            .collect()
    }

    /// Every present field parsed, with one error per field that failed.
    /// A failed field stays `None`.
    fn parse(self) -> (PreferencesPatch, Vec<PreferenceFieldError>) {
        let mut errors = Vec::new();
        let patch = PreferencesPatch {
            language: parse_field(PreferenceField::Language, self.language, &mut errors),
            theme: parse_field(PreferenceField::Theme, self.theme, &mut errors),
            basemap: parse_field(PreferenceField::Basemap, self.basemap, &mut errors),
            start_location: parse_start_location(self.start_location, &mut errors),
            external_image_consent: parse_field(
                PreferenceField::ExternalImageConsent,
                self.external_image_consent,
                &mut errors,
            ),
        };
        (patch, errors)
    }
}

fn parse_field<T: DeserializeOwned>(
    field: PreferenceField,
    value: Option<Value>,
    errors: &mut Vec<PreferenceFieldError>,
) -> Option<T> {
    let parsed = serde_json::from_value(value?);
    if parsed.is_err() {
        errors.push(PreferenceFieldError {
            field,
            code: PreferenceErrorCode::InvalidValue,
        });
    }
    parsed.ok()
}

/// `null` clears the location, so it parses to `Some(None)`.
fn parse_start_location(
    value: Option<Value>,
    errors: &mut Vec<PreferenceFieldError>,
) -> Option<Option<StartLocation>> {
    let code = match value? {
        Value::Null => return Some(None),
        value => match serde_json::from_value::<StartLocation>(value) {
            Ok(location) if location.in_range() => return Some(Some(location)),
            Ok(_) => PreferenceErrorCode::OutOfRange,
            Err(_) => PreferenceErrorCode::InvalidValue,
        },
    };
    errors.push(PreferenceFieldError {
        field: PreferenceField::StartLocation,
        code,
    });
    None
}

impl PreferencesPatch {
    fn apply(self, mut prefs: UserPreferences) -> UserPreferences {
        if let Some(language) = self.language {
            prefs.language = language;
        }
        if let Some(theme) = self.theme {
            prefs.theme = theme;
        }
        if let Some(basemap) = self.basemap {
            prefs.basemap = basemap;
        }
        if let Some(start_location) = self.start_location {
            prefs.start_location = start_location;
        }
        if let Some(consent) = self.external_image_consent {
            prefs.external_image_consent = consent;
        }
        prefs
    }
}

/// The user's saved preferences, or the defaults when they never saved any.
fn load(conn: &Connection, user_id: i64) -> Result<UserPreferences, AuthError> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT prefs_json FROM user_preferences WHERE user_id = ?1",
            [user_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored.map_or_else(UserPreferences::default, |text| from_stored(user_id, &text)))
}

/// Each stored field that does not parse falls back to its default alone.
fn from_stored(user_id: i64, text: &str) -> UserPreferences {
    let mut object = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(object)) => object,
        _ => {
            tracing::warn!(
                user = user_id,
                "stored preferences unreadable, using defaults"
            );
            Map::new()
        }
    };
    let (patch, errors) = PatchBody::take(&mut object).parse();
    for error in errors {
        tracing::warn!(
            user = user_id,
            field = ?error.field,
            "stored preference unreadable, using its default"
        );
    }
    patch.apply(UserPreferences::default())
}

fn save(conn: &Connection, user_id: i64, prefs: &UserPreferences) -> Result<(), AuthError> {
    let text = serde_json::to_string(prefs).expect("preferences serialize");
    conn.execute(
        "INSERT INTO user_preferences (user_id, prefs_json) VALUES (?1, ?2)
         ON CONFLICT (user_id) DO UPDATE SET prefs_json = excluded.prefs_json",
        (user_id, text),
    )?;
    Ok(())
}

fn user_exists(conn: &Connection, user_id: i64) -> Result<bool, AuthError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE id = ?1)",
        [user_id],
        |row| row.get(0),
    )?)
}

fn user_id_of(actor: &Actor) -> Result<i64, AuthError> {
    match actor {
        Actor::User { id, .. } => Ok(*id),
        Actor::Service { .. } => Err(AuthError::SessionExpired),
    }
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

/// The caller's preferences, or the defaults when they never saved any.
#[utoipa::path(get, path = "/me/preferences", responses((status = 200, body = UserPreferences)))]
async fn get_preferences(
    State(accounts): State<Accounts>,
    actor: Actor,
) -> Result<Json<UserPreferences>, AuthError> {
    let id = user_id_of(&actor)?;
    let prefs = accounts
        .inner
        .store
        .read(move |conn| load(conn, id))
        .await?;
    Ok(Json(prefs))
}

/// Changes the named fields and answers the saved whole. A body with any
/// bad field saves nothing. The audit row names the fields, never their
/// values.
#[utoipa::path(patch, path = "/me/preferences", request_body = UserPreferencesPatch, responses(
    (status = 200, body = UserPreferences),
    (status = 422, description = "`invalid_preferences`; `params` holds the field errors", body = PreferenceFieldErrors),
))]
async fn patch_preferences(
    State(accounts): State<Accounts>,
    actor: Actor,
    SmallJson(body): SmallJson<PatchBody>,
) -> Result<(Extension<AuditOutcome>, Json<UserPreferences>), AuthError> {
    let id = user_id_of(&actor)?;
    let named = body.named();
    let (patch, errors) = body.parse();
    if !errors.is_empty() {
        return Err(AuthError::InvalidPreferences(errors));
    }
    // A revoked consent must survive a crash, or an image could leave after a restart.
    let durability = if named.contains(&PreferenceField::ExternalImageConsent) {
        Durability::Critical
    } else {
        Durability::Normal
    };
    let prefs = accounts
        .inner
        .store
        .write(durability, move |tx| {
            if !user_exists(tx, id)? {
                return Err(AuthError::SessionExpired);
            }
            let prefs = patch.apply(load(tx, id)?);
            save(tx, id, &prefs)?;
            Ok(prefs)
        })
        .await?;
    let mut outcome = Map::new();
    outcome.insert(
        "changed".to_owned(),
        serde_json::to_value(named).expect("field names serialize"),
    );
    Ok((Extension(AuditOutcome(outcome)), Json(prefs)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_null_start_location_is_none() {
        let prefs = from_stored(1, r#"{"language":"en","start_location":null}"#);
        assert_eq!(prefs.language, UiLanguage::En);
        assert_eq!(prefs.start_location, None);
    }

    #[test]
    fn stored_out_of_range_location_falls_back() {
        let prefs = from_stored(
            1,
            r#"{"start_location":{"lat":95,"lon":0},"theme":"light"}"#,
        );
        assert_eq!(prefs.start_location, None);
        assert_eq!(prefs.theme, UiTheme::Light);
    }

    #[test]
    fn stored_unknown_keys_are_ignored() {
        let prefs = from_stored(1, r#"{"notifications":{"x":1},"basemap":"satellite"}"#);
        assert_eq!(prefs.basemap, PreferredBasemap::Satellite);
    }

    #[test]
    fn named_fields_follow_field_order() {
        let body: PatchBody =
            serde_json::from_value(serde_json::json!({ "start_location": null, "language": "ko" }))
                .unwrap();
        assert_eq!(
            body.named(),
            [PreferenceField::Language, PreferenceField::StartLocation]
        );
    }
}
