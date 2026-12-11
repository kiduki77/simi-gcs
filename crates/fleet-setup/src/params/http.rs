//! `GET /api/fleet/v1/vehicles/{sysid}/params`, `POST .../params/fetch` and
//! `GET /api/fleet/v1/param-metadata/{set}`, and the fetch view the app stream sends.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::{LinkUnavailable, Sysid};
use serde::Serialize;
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, Params as ErrorParams, Role, RouteSpec,
    Routes,
};
use simi_mavlink::{Firmware, IntType, ParamType, ParamValue};
use utoipa::ToSchema;

use super::fetch::{
    Book, FetchFailure, FetchRefusal, FetchState, ParamList, Params, VehicleParams,
};
use super::metadata::{self, MetadataSupport, ParamMetadataSet, SetId};
use super::sections::{self, SetupSection};

const READ: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Operator),
    audit: Audit::NotAudited("read only"),
    assistant: AssistantClass::Read,
};

impl Params {
    pub fn routes(&self) -> Routes {
        Routes::new()
            .route(simi_http::handler!(list_params), READ)
            .route(
                simi_http::handler!(fetch_params),
                RouteSpec {
                    auth: Auth::Session(Role::Admin),
                    audit: Audit::NotAudited("reads the vehicle and changes nothing"),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .route(simi_http::handler!(param_metadata), READ)
            .with_state(self.clone())
    }

    /// Every vehicle's fetch, by sysid, as the app stream sends it.
    pub fn fetch_views(book: &Book) -> Vec<ParamFetchView> {
        book.vehicles
            .iter()
            .map(|(sysid, vehicle)| ParamFetchView {
                sysid: sysid.get(),
                fetch: ParamFetchState::from(&vehicle.fetch),
            })
            .collect()
    }
}

/// One vehicle's fetch, after it moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ParamFetchView {
    pub sysid: u8,
    pub fetch: ParamFetchState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ParamFetchState {
    /// Nothing fetched since the vehicle connected.
    NotFetched,
    Fetching {
        /// Unix milliseconds.
        started_at: i64,
        received: u16,
        /// Unknown until the vehicle sends its first parameter.
        count: Option<u16>,
    },
    Fetched {
        at: i64,
        count: u16,
    },
    /// The list from before, if any, is still served.
    Failed {
        at: i64,
        reason: ParamFetchFailure,
    },
}

/// Why a fetch ended without a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ParamFetchFailure {
    LinkDown,
    VehicleIdentityConflict,
    VehicleIdentityRestricted,
    LinkSigningPending,
    LinkCongested,
    ParamListBusy,
    ProfileUnresolved,
    VehicleUnsupported {
        mav_type: u8,
    },
    /// The vehicle stopped answering before it said how many parameters it has.
    ParamListTimeout,
    /// The vehicle stopped answering with indexes missing.
    ParamListIncomplete {
        received: u16,
        count: u16,
    },
}

impl From<FetchFailure> for ParamFetchFailure {
    fn from(failure: FetchFailure) -> Self {
        match failure {
            FetchFailure::Link(LinkUnavailable::NoRoute) => ParamFetchFailure::LinkDown,
            FetchFailure::Link(LinkUnavailable::IdentityConflict) => {
                ParamFetchFailure::VehicleIdentityConflict
            }
            FetchFailure::Link(LinkUnavailable::IdentityRestricted) => {
                ParamFetchFailure::VehicleIdentityRestricted
            }
            FetchFailure::Link(LinkUnavailable::SigningPending) => {
                ParamFetchFailure::LinkSigningPending
            }
            FetchFailure::Link(LinkUnavailable::Congested) => ParamFetchFailure::LinkCongested,
            FetchFailure::Busy => ParamFetchFailure::ParamListBusy,
            FetchFailure::ProfileUnresolved => ParamFetchFailure::ProfileUnresolved,
            FetchFailure::VehicleUnsupported { mav_type } => {
                ParamFetchFailure::VehicleUnsupported { mav_type }
            }
            FetchFailure::NoResponse => ParamFetchFailure::ParamListTimeout,
            FetchFailure::Incomplete { received, count } => {
                ParamFetchFailure::ParamListIncomplete { received, count }
            }
        }
    }
}

fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

impl From<&FetchState> for ParamFetchState {
    fn from(state: &FetchState) -> Self {
        match *state {
            FetchState::NotFetched => ParamFetchState::NotFetched,
            FetchState::Fetching {
                started,
                received,
                count,
            } => ParamFetchState::Fetching {
                started_at: unix_ms(started),
                received,
                count,
            },
            FetchState::Fetched { at, count } => ParamFetchState::Fetched {
                at: unix_ms(at),
                count,
            },
            FetchState::Failed { at, failure } => ParamFetchState::Failed {
                at: unix_ms(at),
                reason: failure.into(),
            },
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VehicleParamsView {
    pub sysid: u8,
    pub fetch: ParamFetchState,
    /// `None` until a fetch in the vehicle's current connection succeeds.
    pub list: Option<ParamListView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ParamListView {
    /// Names this list. A parameter write sends it back as `list_revision`.
    pub revision: u64,
    pub firmware: ParamFirmware,
    /// From AUTOPILOT_VERSION, such as `4.5.7`. `None` when the vehicle has not said.
    pub firmware_version: Option<String>,
    /// Unix milliseconds.
    pub fetched_at: i64,
    /// The descriptions to show with this list, from `GET /param-metadata/{set}`.
    pub metadata: ParamMetadataChoice,
    /// By name.
    pub params: Vec<ParamRow>,
    /// The setup tabs' groups, filled with the parameters this vehicle has.
    pub sections: Vec<SetupSection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ParamFirmware {
    Ardupilot,
    Px4,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ParamMetadataChoice {
    /// Such as `ardupilot-4.5`.
    pub set: String,
    pub support: MetadataSupport,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ParamRow {
    pub name: String,
    /// A JSON integer for integer types, so screens can tell `1` from `1.0`. `None` when the
    /// vehicle holds NaN or infinity, which JSON cannot carry.
    #[schema(value_type = Option<f64>)]
    pub value: Option<serde_json::Number>,
    #[serde(rename = "type")]
    pub ty: ParamTypeName,
    pub index: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ParamTypeName {
    Uint8,
    Int8,
    Uint16,
    Int16,
    Uint32,
    Int32,
    Real32,
}

impl From<ParamType> for ParamTypeName {
    fn from(ty: ParamType) -> Self {
        match ty {
            ParamType::Int(IntType::U8) => ParamTypeName::Uint8,
            ParamType::Int(IntType::I8) => ParamTypeName::Int8,
            ParamType::Int(IntType::U16) => ParamTypeName::Uint16,
            ParamType::Int(IntType::I16) => ParamTypeName::Int16,
            ParamType::Int(IntType::U32) => ParamTypeName::Uint32,
            ParamType::Int(IntType::I32) => ParamTypeName::Int32,
            ParamType::Real32 => ParamTypeName::Real32,
        }
    }
}

/// A float32 as the shortest decimal that reads back as the same float32, so 0.1 shows as 0.1
/// rather than 0.10000000149011612.
pub(crate) fn number(value: ParamValue) -> Option<serde_json::Number> {
    match value {
        ParamValue::Int(int) => Some(int.into()),
        ParamValue::Real(real) => real
            .to_string()
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64),
    }
}

fn list_view(list: &ParamList) -> ParamListView {
    let choice = metadata::choose(list.firmware, list.version);
    ParamListView {
        revision: list.revision,
        firmware: match list.firmware {
            Firmware::ArduPilot => ParamFirmware::Ardupilot,
            Firmware::Px4 => ParamFirmware::Px4,
        },
        firmware_version: list
            .version
            .map(|v| format!("{}.{}.{}", v.major, v.minor, v.patch)),
        fetched_at: unix_ms(list.fetched_at),
        metadata: ParamMetadataChoice {
            set: choice.set.to_string(),
            support: choice.support,
        },
        params: list
            .params
            .iter()
            .map(|(name, param)| ParamRow {
                name: name.as_str().to_owned(),
                value: number(param.value),
                ty: param.ty.into(),
                index: param.index,
            })
            .collect(),
        sections: sections::resolve(list.firmware, |name| {
            ops_api::ParamName::new(name).is_some_and(|name| list.params.contains_key(&name))
        }),
    }
}

fn vehicle_view(sysid: Sysid, vehicle: &VehicleParams) -> VehicleParamsView {
    VehicleParamsView {
        sysid: sysid.get(),
        fetch: ParamFetchState::from(&vehicle.fetch),
        list: vehicle.list.as_deref().map(list_view),
    }
}

fn sysid(value: u8) -> Result<Sysid, ParamsError> {
    Sysid::new(value).ok_or(ParamsError::InvalidSysid)
}

/// The vehicle's list as of its last fetch in this connection, and the fetch's state.
#[utoipa::path(get, path = "/vehicles/{sysid}/params", params(("sysid" = u8, Path)),
    responses((status = 200, body = VehicleParamsView)))]
async fn list_params(
    State(params): State<Params>,
    Path(sysid_value): Path<u8>,
) -> Result<Json<VehicleParamsView>, ParamsError> {
    let sysid = sysid(sysid_value)?;
    let book = params.book();
    let vehicle = book
        .vehicles
        .get(&sysid)
        .ok_or(ParamsError::UnknownVehicle)?;
    Ok(Json(vehicle_view(sysid, vehicle)))
}

/// Starts a full fetch. Answers at once. Progress and the end go out on the app stream as `ops`
/// `param_fetch`, and the list is then at `GET /vehicles/{sysid}/params`.
#[utoipa::path(post, path = "/vehicles/{sysid}/params/fetch", params(("sysid" = u8, Path)),
    responses((status = 202, body = ParamFetchView)))]
async fn fetch_params(
    State(params): State<Params>,
    Path(sysid_value): Path<u8>,
) -> Result<(StatusCode, Json<ParamFetchView>), ParamsError> {
    let sysid = sysid(sysid_value)?;
    params.fetch(sysid).map_err(ParamsError::from)?;
    let book = params.book();
    let fetch = book
        .vehicles
        .get(&sysid)
        .map_or(ParamFetchState::NotFetched, |vehicle| {
            ParamFetchState::from(&vehicle.fetch)
        });
    Ok((
        StatusCode::ACCEPTED,
        Json(ParamFetchView {
            sysid: sysid.get(),
            fetch,
        }),
    ))
}

/// One firmware series' parameter descriptions. The set never changes within a release.
#[utoipa::path(get, path = "/param-metadata/{set}", params(("set" = String, Path)),
    responses((status = 200, body = ParamMetadataSet)))]
async fn param_metadata(
    Path(set): Path<String>,
) -> Result<Json<&'static ParamMetadataSet>, ParamsError> {
    let id = SetId::parse(&set).ok_or(ParamsError::MetadataUnavailable)?;
    Ok(Json(metadata::set(id)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamsError {
    /// Not 1..=250.
    InvalidSysid,
    UnknownVehicle,
    ProfileUnresolved,
    /// Not a multirotor.
    VehicleUnsupported {
        mav_type: u8,
    },
    LinkDown,
    IdentityUnverified,
    ParamListBusy,
    MetadataUnavailable,
}

impl From<FetchRefusal> for ParamsError {
    fn from(refusal: FetchRefusal) -> Self {
        match refusal {
            FetchRefusal::UnknownVehicle => ParamsError::UnknownVehicle,
            FetchRefusal::ProfileUnresolved => ParamsError::ProfileUnresolved,
            FetchRefusal::VehicleUnsupported { mav_type } => {
                ParamsError::VehicleUnsupported { mav_type }
            }
            FetchRefusal::LinkDown => ParamsError::LinkDown,
            FetchRefusal::IdentityUnverified => ParamsError::IdentityUnverified,
            FetchRefusal::Busy => ParamsError::ParamListBusy,
        }
    }
}

impl DomainError for ParamsError {
    fn code(&self) -> &'static str {
        match self {
            ParamsError::InvalidSysid => "invalid_sysid",
            ParamsError::UnknownVehicle => "unknown_vehicle",
            ParamsError::ProfileUnresolved => "profile_unresolved",
            ParamsError::VehicleUnsupported { .. } => "vehicle_unsupported",
            ParamsError::LinkDown => "link_down",
            ParamsError::IdentityUnverified => "identity_unverified",
            ParamsError::ParamListBusy => "param_list_busy",
            ParamsError::MetadataUnavailable => "metadata_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ParamsError::InvalidSysid => StatusCode::UNPROCESSABLE_ENTITY,
            ParamsError::UnknownVehicle | ParamsError::MetadataUnavailable => StatusCode::NOT_FOUND,
            ParamsError::ProfileUnresolved
            | ParamsError::VehicleUnsupported { .. }
            | ParamsError::IdentityUnverified
            | ParamsError::ParamListBusy => StatusCode::CONFLICT,
            ParamsError::LinkDown => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> ErrorParams {
        let mut params = ErrorParams::new();
        if let ParamsError::VehicleUnsupported { mav_type } = self {
            params.insert("mav_type".to_owned(), (*mav_type).into());
        }
        params
    }

    /// A fetch's timeout now ends the fetch on the stream instead of an HTTP answer, and a list
    /// that is not loaded yet is `list: null`. A list exists only with known firmware, so the
    /// sections are never unavailable for want of it.
    fn situations() -> &'static [&'static str] {
        &[
            "vehicle_parameters_param_list_busy",
            "vehicle_parameters_param_list_timeout",
            "vehicle_parameters_profile_unresolved",
            "vehicle_parameters_metadata_unavailable",
            "vehicle_parameters_parameters_not_loaded",
            "vehicle_parameters_setup_catalog_unavailable",
            "pymavlink_parameter_transport_download_params_param_list_busy",
            "pymavlink_parameter_transport_run_parameter_download_param_list_timeout",
        ]
    }
}

impl std::fmt::Display for ParamsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for ParamsError {}

impl IntoResponse for ParamsError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_keep_integers_and_short_floats() {
        let text = |value| number(value).map(|n| n.to_string());
        assert_eq!(text(ParamValue::Int(-3)).as_deref(), Some("-3"));
        assert_eq!(text(ParamValue::Real(0.1)).as_deref(), Some("0.1"));
        assert_eq!(text(ParamValue::Real(1.0)).as_deref(), Some("1.0"));
        assert_eq!(text(ParamValue::Real(f32::NAN)), None);
    }
}
