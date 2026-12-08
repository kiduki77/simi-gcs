//! `POST /pad-orders` and `DELETE /pad-orders/{id}` (spec FLT-11). Where each vehicle stands in
//! its order is in the vehicle's snapshot, under `pending.pad_order`.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::{PadOrderId, Sysid};
use serde::{Deserialize, Serialize};
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec, Routes,
};
use utoipa::ToSchema;

use super::pad_order::Layer;
use crate::command::issue::Commander;

const MAX_VEHICLES: usize = 16;
/// The old GCS's default gap between a climbing vehicle's layer and the one above it.
const DEFAULT_VERTICAL_MINIMUM_M: f64 = 15.0;
const MAX_ALT_M: f64 = 10_000.0;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct RegisterPadOrder {
    /// 2 to 16 vehicles, each once.
    vehicles: Vec<PadVehicle>,
    /// How far above a vehicle's layer every higher vehicle must be before it leaves its layer.
    /// 15 when left out.
    #[schema(exclusive_minimum = 0.0, maximum = 10_000.0)]
    vertical_minimum_m: Option<f64>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct PadVehicle {
    #[schema(minimum = 1, maximum = 250)]
    sysid: u8,
    /// The layer it climbs and descends in over its pad, metres above home.
    #[schema(exclusive_minimum = 0.0, maximum = 10_000.0)]
    layer_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct PadOrderCreated {
    pub id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PadOrderError {
    /// `problem` names what is wrong.
    InvalidPadOrder {
        problem: String,
    },
    UnknownPadOrder,
}

impl DomainError for PadOrderError {
    fn code(&self) -> &'static str {
        match self {
            Self::InvalidPadOrder { .. } => "invalid_pad_order",
            Self::UnknownPadOrder => "unknown_pad_order",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::InvalidPadOrder { .. } => StatusCode::BAD_REQUEST,
            Self::UnknownPadOrder => StatusCode::NOT_FOUND,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let Self::InvalidPadOrder { problem } = self {
            params.insert("problem".to_owned(), problem.clone().into());
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl IntoResponse for PadOrderError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

/// The pad order routes, for `/api/ops/v1`.
pub fn routes(commander: Commander) -> Routes {
    let spec = |name| RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::Audited(EventKind::flight_command(name)),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(
            simi_http::handler!(register_pad_order),
            spec("ops.pad_order.register"),
        )
        .route(
            simi_http::handler!(delete_pad_order),
            spec("ops.pad_order.delete"),
        )
        .with_state(commander)
}

/// Registers vehicles that share a pad. Higher layers leave first and lower layers land first:
/// the server pauses a vehicle until its turn and resumes it then. It never starts one; the
/// operator arms and starts each mission. A vehicle already in another order moves to this one.
/// Any flight command other than arm, camera, gimbal, speed and motor commands takes the vehicle
/// out of the order, and a mission_start to a vehicle it holds is refused as `pad_order_held`.
#[utoipa::path(
    post,
    path = "/pad-orders",
    request_body = RegisterPadOrder,
    responses((status = 201, body = PadOrderCreated))
)]
async fn register_pad_order(
    State(commander): State<Commander>,
    Json(body): Json<RegisterPadOrder>,
) -> Result<(StatusCode, Json<PadOrderCreated>), PadOrderError> {
    let (layers, vertical_minimum_m) = layers(body)?;
    let id = commander.register_pad_order(&layers, vertical_minimum_m);
    Ok((StatusCode::CREATED, Json(PadOrderCreated { id: id.0 })))
}

/// Ends a pad order. A vehicle it holds stays held until the operator commands it.
#[utoipa::path(
    delete,
    path = "/pad-orders/{id}",
    params(("id" = u64, Path, minimum = 1)),
    responses((status = 204))
)]
async fn delete_pad_order(
    State(commander): State<Commander>,
    Path(id): Path<u64>,
) -> Result<StatusCode, PadOrderError> {
    if commander.delete_pad_order(PadOrderId(id)) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(PadOrderError::UnknownPadOrder)
    }
}

fn layers(body: RegisterPadOrder) -> Result<(Vec<Layer>, f64), PadOrderError> {
    let invalid = |problem: String| PadOrderError::InvalidPadOrder { problem };
    let height = |value: f64| value.is_finite() && value > 0.0 && value <= MAX_ALT_M;
    if !(2..=MAX_VEHICLES).contains(&body.vehicles.len()) {
        return Err(invalid(format!(
            "an order has 2 to {MAX_VEHICLES} vehicles"
        )));
    }
    let vertical_minimum_m = body
        .vertical_minimum_m
        .unwrap_or(DEFAULT_VERTICAL_MINIMUM_M);
    if !height(vertical_minimum_m) {
        return Err(invalid(
            "vertical_minimum_m must be above 0 and at most 10000".to_owned(),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut layers = Vec::with_capacity(body.vehicles.len());
    for vehicle in body.vehicles {
        let sysid = Sysid::new(vehicle.sysid)
            .ok_or_else(|| invalid(format!("sysid {} is not a vehicle", vehicle.sysid)))?;
        if !seen.insert(sysid) {
            return Err(invalid(format!("sysid {} is listed twice", vehicle.sysid)));
        }
        if !height(vehicle.layer_m) {
            return Err(invalid(format!(
                "layer_m of sysid {} must be above 0 and at most 10000",
                vehicle.sysid
            )));
        }
        layers.push(Layer {
            sysid,
            layer_m: vehicle.layer_m,
        });
    }
    Ok((layers, vertical_minimum_m))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(json: &str) -> RegisterPadOrder {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn an_order_needs_two_distinct_vehicles_with_layers_above_home() {
        let (found, vmin) = layers(body(
            r#"{"vehicles":[{"sysid":1,"layer_m":40},{"sysid":2,"layer_m":20}]}"#,
        ))
        .unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(vmin, 15.0);
        for bad in [
            r#"{"vehicles":[{"sysid":1,"layer_m":40}]}"#,
            r#"{"vehicles":[{"sysid":1,"layer_m":40},{"sysid":1,"layer_m":20}]}"#,
            r#"{"vehicles":[{"sysid":1,"layer_m":40},{"sysid":0,"layer_m":20}]}"#,
            r#"{"vehicles":[{"sysid":1,"layer_m":40},{"sysid":2,"layer_m":0}]}"#,
            r#"{"vehicles":[{"sysid":1,"layer_m":40},{"sysid":2,"layer_m":20}],"vertical_minimum_m":-1}"#,
        ] {
            assert_eq!(
                layers(body(bad)).map(drop).unwrap_err().code(),
                "invalid_pad_order",
                "{bad}"
            );
        }
        assert!(
            serde_json::from_str::<RegisterPadOrder>(r#"{"vehicles":[],"source":"pad_order"}"#)
                .is_err()
        );
    }
}
