//! `GET /api/fleet/v1/vehicles/{sysid}/param-compare` (spec FLT-36): the linked design's parameter
//! baseline beside the vehicle's values, and the port the assembly fills with the registry's
//! linked design.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, State};
use design_api::{ParamBaseline, VehicleDesignRef};
use ops_api::{ParamName, Sysid};
use serde::Serialize;
use simi_http::{AssistantClass, Audit, Auth, BoxFuture, Role, RouteSpec};
use simi_mavlink::Firmware;
use utoipa::ToSchema;

use crate::params::{ParamFirmware, number};
use crate::wizard::{Setup, SetupError, Vehicle, firmware_name, is_safety_param, same_on_wire};

pub(crate) const COMPARE: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Operator),
    audit: Audit::NotAudited("read only"),
    assistant: AssistantClass::Read,
};

/// The registry could not say which design the vehicle is linked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesignUnavailable;

/// The design linked to a registered vehicle. `None` when the vehicle has no design or is not
/// registered.
pub trait LinkedDesigns: Send + Sync {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<(VehicleDesignRef, ParamBaseline)>, DesignUnavailable>>;
}

/// The design's values for one firmware.
pub(crate) fn values_for(
    baseline: &ParamBaseline,
    firmware: Firmware,
) -> &BTreeMap<design_api::ParamName, f64> {
    match firmware {
        Firmware::ArduPilot => &baseline.ardupilot,
        Firmware::Px4 => &baseline.px4,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompareState {
    Same,
    Differs,
    MissingOnVehicle,
}

/// How a proposed or design value stands against the vehicle's list.
pub(crate) struct Against {
    pub state: CompareState,
    pub safety: bool,
}

impl Against {
    pub(crate) fn of(vehicle: &Vehicle, name: &str, value: f64) -> Against {
        let state = match vehicle.value(name) {
            None => CompareState::MissingOnVehicle,
            Some(current) if same_on_wire(current, value) => CompareState::Same,
            Some(_) => CompareState::Differs,
        };
        Against {
            state,
            safety: is_safety_param(name),
        }
    }

    /// Only a parameter the vehicle has, and never a safety one, may be picked.
    pub(crate) fn selectable(&self) -> bool {
        self.state != CompareState::MissingOnVehicle && !self.safety
    }
}

/// The vehicle's value of `name` as the list shows it.
pub(crate) fn current_number(vehicle: &Vehicle, name: &str) -> Option<serde_json::Number> {
    let name = ParamName::new(name)?;
    vehicle
        .current
        .list
        .params
        .get(&name)
        .and_then(|param| number(param.value))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CompareRow {
    pub name: String,
    pub design_value: f64,
    /// `None` when the vehicle has no such parameter.
    #[schema(value_type = Option<f64>)]
    pub current: Option<serde_json::Number>,
    pub state: CompareState,
    /// A failsafe, geofence, return or arming parameter.
    pub safety: bool,
    /// Whether the row may be picked for a write: on the vehicle, and not a safety parameter.
    pub selectable: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ParamCompareView {
    /// The vehicle is not registered or has no linked design.
    NoDesign,
    /// The linked design has no values for the vehicle's firmware.
    NoValues { design: VehicleDesignRef },
    Compared {
        design: VehicleDesignRef,
        firmware: ParamFirmware,
        list_revision: u64,
        rows: Vec<CompareRow>,
    },
}

/// The linked design's values for the vehicle's firmware beside the vehicle's current values.
#[utoipa::path(get, path = "/vehicles/{sysid}/param-compare",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 200, body = ParamCompareView)))]
pub(crate) async fn param_compare(
    State(setup): State<Setup>,
    Path(sysid): Path<u8>,
) -> Result<Json<ParamCompareView>, SetupError> {
    let vehicle = setup.vehicle(sysid)?;
    let Some((design, baseline)) = setup.linked(vehicle.sysid).await? else {
        return Ok(Json(ParamCompareView::NoDesign));
    };
    let values = values_for(&baseline, vehicle.firmware());
    if values.is_empty() {
        return Ok(Json(ParamCompareView::NoValues { design }));
    }
    let rows = values
        .iter()
        .map(|(name, design_value)| {
            let against = Against::of(&vehicle, name.as_str(), *design_value);
            CompareRow {
                name: name.as_str().to_owned(),
                design_value: *design_value,
                current: current_number(&vehicle, name.as_str()),
                state: against.state,
                safety: against.safety,
                selectable: against.selectable(),
            }
        })
        .collect();
    Ok(Json(ParamCompareView::Compared {
        design,
        firmware: firmware_name(vehicle.firmware()),
        list_revision: vehicle.current.list.revision,
        rows,
    }))
}
