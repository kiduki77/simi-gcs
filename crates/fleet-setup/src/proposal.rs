//! `POST /api/fleet/v1/vehicles/{sysid}/param-proposal/preview` and `.../param-proposal/apply`
//! (spec FLT-36): a design's parameter proposal beside the vehicle's values, and the
//! administrator's apply of the rows they picked through the parameter batch (FLT-30).
//!
//! A proposal is written only to a vehicle linked to its design, on its firmware, and never its
//! safety rows or rows the vehicle lacks.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use design_api::{ParamProposal, ProposalFirmware, ProposalItem, VehicleDesignRef, read_proposal};
use ops_api::{GuardSite, ParamName};
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use simi_http::{Actor, EventKind};
use simi_mavlink::Firmware;
use utoipa::ToSchema;

use crate::compare::{Against, CompareState, current_number};
use crate::params::write::{Source, described, plan_on};
use crate::params::{Change, MAX_BATCH_ROWS, ParamRange, RangeCheck, WriteError};
use crate::wizard::{SetupApplied, SetupError, SetupPlanView, Vehicle};

const PROPOSAL_APPLY: EventKind = EventKind::setting("fleet.params.proposal_apply");

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposalPreviewBody {
    /// A `ParamProposal` as its file holds it.
    #[schema(value_type = Object)]
    pub proposal: serde_json::Value,
    /// The rows to plan. Without it, nothing is planned.
    #[serde(default)]
    pub selected: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposalApplyBody {
    #[schema(value_type = Object)]
    pub proposal: serde_json::Value,
    /// 1 to 256 parameter names of the proposal.
    pub selected: Vec<String>,
    pub plan_digest: String,
    #[serde(default)]
    pub confirm_out_of_range: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DesignMatch {
    /// The proposal's design is the one linked to the vehicle.
    Linked,
    /// The vehicle is linked to another design.
    Other,
    /// The vehicle is not registered or has no linked design.
    None,
}

/// Why a proposal row cannot be picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RowBlock {
    DesignMismatch,
    FirmwareMismatch,
    /// A failsafe, geofence, return or arming parameter.
    Safety,
    MissingOnVehicle,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ProposalRow {
    pub name: String,
    pub proposed: f64,
    #[schema(value_type = Option<f64>)]
    pub current: Option<serde_json::Number>,
    pub reason: String,
    pub source: String,
    pub state: CompareState,
    pub safety: bool,
    /// The proposed value against the descriptions' range. `None` when the vehicle lacks the
    /// parameter.
    pub range: Option<ParamRange>,
    pub selectable: bool,
    pub blocked_by: Option<RowBlock>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ProposalView {
    pub design_match: DesignMatch,
    pub firmware_match: bool,
    pub rows: Vec<ProposalRow>,
    /// The batch for the picked rows that differ. `None` when nothing was picked.
    pub plan: Option<SetupPlanView>,
}

fn firmware_of(proposal: &ParamProposal) -> Firmware {
    match proposal.firmware {
        ProposalFirmware::Ardupilot => Firmware::ArduPilot,
        ProposalFirmware::Px4 => Firmware::Px4,
    }
}

fn read(value: &serde_json::Value) -> Result<ParamProposal, SetupError> {
    let bytes = serde_json::to_vec(value).expect("a JSON value serializes");
    read_proposal(&bytes).map_err(|invalid| SetupError::ProposalInvalid(invalid.problem))
}

/// What keeps `item` from being written to `vehicle` whatever design it is linked to.
fn row_block(vehicle: &Vehicle, item: &ProposalItem) -> Option<RowBlock> {
    let against = Against::of(vehicle, item.name.as_str(), item.value);
    if against.safety {
        Some(RowBlock::Safety)
    } else if against.state == CompareState::MissingOnVehicle {
        Some(RowBlock::MissingOnVehicle)
    } else {
        None
    }
}

/// The selected rows as batch changes, refusing a name the proposal lacks or a row that cannot
/// be picked.
fn selected_changes(
    vehicle: &Vehicle,
    proposal: &ParamProposal,
    selected: &[String],
) -> Result<Vec<Change>, SetupError> {
    selected
        .iter()
        .map(|name| {
            let item = proposal
                .items
                .iter()
                .find(|item| item.name.as_str() == name)
                .ok_or_else(|| SetupError::ProposalRowUnknown(name.clone()))?;
            if let Some(reason) = row_block(vehicle, item) {
                return Err(SetupError::ProposalRowNotSelectable {
                    name: name.clone(),
                    reason,
                });
            }
            let name = ParamName::new(item.name.as_str())
                .expect("a design parameter name is a MAVLink id");
            Ok(Change {
                name,
                value: item.value,
            })
        })
        .collect()
}

/// The proposal's rows beside the vehicle's values, which of them can be picked, and the plan for
/// the picked rows.
#[utoipa::path(post, path = "/vehicles/{sysid}/param-proposal/preview",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = ProposalPreviewBody,
    responses((status = 200, body = ProposalView)))]
pub(crate) async fn proposal_preview(
    State(setup): State<crate::wizard::Setup>,
    Path(sysid): Path<u8>,
    Json(body): Json<ProposalPreviewBody>,
) -> Result<Json<ProposalView>, SetupError> {
    let proposal = read(&body.proposal)?;
    let vehicle = setup.vehicle(sysid)?;
    let design_match = match setup.linked(vehicle.sysid).await? {
        Some((linked, _)) if linked == proposal.design => DesignMatch::Linked,
        Some(_) => DesignMatch::Other,
        None => DesignMatch::None,
    };
    let firmware_match = firmware_of(&proposal) == vehicle.firmware();
    let refused = if design_match != DesignMatch::Linked {
        Some(RowBlock::DesignMismatch)
    } else if !firmware_match {
        Some(RowBlock::FirmwareMismatch)
    } else {
        None
    };
    let rows = proposal
        .items
        .iter()
        .map(|item| {
            let name = item.name.as_str();
            let against = Against::of(&vehicle, name, item.value);
            let blocked_by = refused.or_else(|| row_block(&vehicle, item));
            let range = ParamName::new(name)
                .filter(|_| against.state != CompareState::MissingOnVehicle)
                .map(|name| {
                    RangeCheck::of(described(&vehicle.current.list, &name), item.value).into()
                });
            ProposalRow {
                name: name.to_owned(),
                proposed: item.value,
                current: current_number(&vehicle, name),
                reason: item.reason.clone(),
                source: item.source.clone(),
                state: against.state,
                safety: against.safety,
                range,
                selectable: blocked_by.is_none(),
                blocked_by,
            }
        })
        .collect();
    let plan = match (&body.selected, refused) {
        (Some(selected), None) => {
            let changes = selected_changes(&vehicle, &proposal, selected)?;
            let plan = plan_on(vehicle.sysid, &vehicle.current, &changes)?;
            Some(SetupPlanView::of(&plan, &[]))
        }
        _ => None,
    };
    Ok(Json(ProposalView {
        design_match,
        firmware_match,
        rows,
        plan,
    }))
}

/// Writes the picked rows that differ as one parameter batch, after checking the vehicle is
/// linked to the proposal's design and runs its firmware, and that every picked row may be
/// written.
#[utoipa::path(post, path = "/vehicles/{sysid}/param-proposal/apply",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = ProposalApplyBody,
    responses((status = 200, body = SetupApplied)))]
pub(crate) async fn proposal_apply(
    actor: Actor,
    State(setup): State<crate::wizard::Setup>,
    Path(sysid): Path<u8>,
    Json(body): Json<ProposalApplyBody>,
) -> Result<Json<SetupApplied>, SetupError> {
    let proposal = read(&body.proposal)?;
    if body.selected.is_empty() {
        return Err(WriteError::NoChanges.into());
    }
    if body.selected.len() > MAX_BATCH_ROWS {
        return Err(WriteError::TooManyChanges.into());
    }
    let vehicle = setup.vehicle(sysid)?;
    let linked = setup.linked(vehicle.sysid).await?.map(|(linked, _)| linked);
    if linked.as_ref() != Some(&proposal.design) {
        return Err(SetupError::ProposalDesignMismatch {
            linked: linked.map(Box::new),
            proposal: Box::new(proposal.design),
        });
    }
    let firmware = firmware_of(&proposal);
    if firmware != vehicle.firmware() {
        return Err(SetupError::ProposalFirmwareMismatch {
            vehicle: vehicle.firmware(),
            proposal: firmware,
        });
    }
    let changes = selected_changes(&vehicle, &proposal, &body.selected)?;
    let plan = plan_on(vehicle.sysid, &vehicle.current, &changes)?;
    let differing: BTreeSet<&ParamName> = plan.rows.iter().map(|row| &row.name).collect();
    let changes: Vec<Change> = changes
        .into_iter()
        .filter(|change| differing.contains(&change.name))
        .collect();
    if changes.is_empty() {
        return Err(WriteError::NoChanges.into());
    }
    let mut context = Map::new();
    context.insert("design".to_owned(), design_json(&proposal.design));
    context.insert("firmware".to_owned(), json!(proposal.firmware));
    let source = Source {
        site: GuardSite::ParamWrite,
        kind: PROPOSAL_APPLY,
        context,
    };
    setup
        .write(
            &vehicle,
            source,
            changes,
            body.plan_digest,
            body.confirm_out_of_range,
            actor,
        )
        .await
}

fn design_json(design: &VehicleDesignRef) -> serde_json::Value {
    serde_json::to_value(design).expect("a design reference serializes")
}
