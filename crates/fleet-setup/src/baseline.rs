//! Airframe baselines (spec FLT-35) and `POST /api/fleet/v1/vehicles/{sysid}/baseline/apply`,
//! which writes the rows that make the vehicle match a shipped baseline, never a safety parameter,
//! through the parameter batch (FLT-30).
//!
//! The baselines are the old GCS's files, exported to `assets/airframe-baselines/`. One candidate
//! function decides which of them a vehicle may see, for the wizard preview, its clone mode and
//! this route alike.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use axum::Json;
use axum::extract::{Path, State};
use ops_api::GuardSite;
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec};
use utoipa::ToSchema;

use crate::params::metadata::MetadataSupport;
use crate::params::write::{Source, plan_on};
use crate::wizard::{
    BankFirmware, Evidence, EvidenceValue, Prefill, SetupApplied, SetupError, SetupPlanView,
    SetupRow, Vehicle, bank, is_safety_param, same_on_wire,
};

pub(crate) const APPLY: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Admin),
    audit: Audit::NotAudited("audited by the handler with the values read back"),
    assistant: AssistantClass::Proposal,
};

const BASELINE_APPLY: EventKind = EventKind::setting("fleet.setup.baseline_apply");

/// In file name order, as the old GCS listed them.
const FILES: [&str; 2] = [
    include_str!("../assets/airframe-baselines/ardupilot-quad-plus-survey-sitl.json"),
    include_str!("../assets/airframe-baselines/px4-x500-survey-sitl.json"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// Measured in SITL: offered only to simulated vehicles.
    SitlExample,
    Vetted,
}

/// A shipped baseline. `match_parameters` pin the frame; the GCS keeps no MAV_TYPE.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Baseline {
    #[serde(rename = "baseline_id")]
    pub id: String,
    title: String,
    firmware: BankFirmware,
    series: Vec<String>,
    provenance: Provenance,
    #[serde(rename = "match")]
    matching: Matching,
    answers: BTreeMap<String, String>,
    parameters: BTreeMap<String, f64>,
    notes: Option<String>,
    #[serde(skip)]
    digest: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Matching {
    parameters: Vec<(String, f64)>,
}

fn baselines() -> &'static [Baseline] {
    static BASELINES: OnceLock<Vec<Baseline>> = OnceLock::new();
    BASELINES.get_or_init(|| {
        FILES
            .iter()
            .map(|text| {
                let mut baseline: Baseline = serde_json::from_str(text)
                    .expect("an embedded airframe baseline matches Baseline");
                baseline.digest = hex::encode(Sha256::digest(text.as_bytes()));
                baseline
            })
            .collect()
    })
}

/// The baselines `vehicle` matches: its firmware, its series, every match parameter, and a
/// simulated vehicle for a SITL example.
pub(crate) fn candidates(vehicle: &Vehicle) -> Vec<&'static Baseline> {
    let Some(series) = vehicle.series() else {
        return Vec::new();
    };
    baselines()
        .iter()
        .filter(|baseline| {
            baseline.firmware.is(vehicle.firmware())
                && baseline.series.contains(&series)
                && baseline
                    .matching
                    .parameters
                    .iter()
                    .all(|(name, value)| vehicle.value(name) == Some(*value))
                && (baseline.provenance != Provenance::SitlExample || vehicle.is_sim())
        })
        .collect()
}

/// Why `baseline/apply` will not write a baseline the vehicle matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BaselineBlock {
    /// The vehicle's firmware series has no verified descriptions.
    NotEditable,
    MissingParameters,
    /// A safety parameter differs; only the wizard's clone mode writes it.
    SafetyRows,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BaselineSummary {
    pub id: String,
    pub title: String,
    pub provenance: Provenance,
    pub notes: Option<String>,
}

/// A matching baseline with the rows that make the vehicle match it.
#[derive(Debug, Serialize, ToSchema)]
pub struct BaselineView {
    #[serde(flatten)]
    pub summary: BaselineSummary,
    /// Send it to `baseline/apply` to write exactly these rows.
    pub plan_digest: String,
    pub rows: Vec<crate::wizard::SetupPlanRow>,
    pub blocked: Option<BaselineBlock>,
}

impl Baseline {
    pub(crate) fn summary(&self) -> BaselineSummary {
        BaselineSummary {
            id: self.id.clone(),
            title: self.title.clone(),
            provenance: self.provenance,
            notes: self.notes.clone(),
        }
    }

    /// The wizard's `baseline` answer when this is the vehicle's only candidate.
    pub(crate) fn match_prefill(&self) -> Prefill {
        let evidence = self
            .matching
            .parameters
            .iter()
            .map(|(name, value)| Evidence::parameter(name, *value))
            .collect();
        Prefill::vehicle(&self.id, evidence)
    }

    /// The checklist answers as they are, and each safety question's option for the value this
    /// baseline sets, the rule's first parameter winning.
    pub(crate) fn prefills(&'static self) -> Vec<(&'static str, Prefill)> {
        let mut found: BTreeMap<&'static str, Prefill> = self
            .answers
            .iter()
            .map(|(question, answer)| {
                let evidence = vec![Evidence::baseline(
                    &self.id,
                    EvidenceValue::Text(answer.clone()),
                )];
                (question.as_str(), Prefill::baseline(answer, evidence))
            })
            .collect();
        for (question, rule) in bank().rules_of(self.firmware) {
            let chosen = rule.iter().find_map(|candidate| {
                let value = *self.parameters.get(&candidate.parameter)?;
                let option = candidate.option_of(value)?;
                Some((candidate.parameter.as_str(), value, option))
            });
            if let Some((name, value, option)) = chosen {
                let evidence = vec![Evidence::baseline(name, EvidenceValue::Number(value))];
                found.insert(question, Prefill::baseline(option, evidence));
            }
        }
        found.into_iter().collect()
    }

    /// The rows that make `vehicle` hold this baseline's values, leaving out the parameters in
    /// `owned`, and the baseline parameters the vehicle lacks.
    pub(crate) fn rows(
        &self,
        vehicle: &Vehicle,
        owned: &BTreeSet<String>,
    ) -> (Vec<SetupRow>, Vec<String>) {
        let mut rows = Vec::new();
        let mut missing = Vec::new();
        for (name, value) in &self.parameters {
            if owned.contains(name) {
                continue;
            }
            match vehicle.value(name) {
                None => missing.push(name.clone()),
                Some(current) if !same_on_wire(current, *value) => {
                    rows.push(SetupRow::from_baseline(name, *value, &self.id));
                }
                Some(_) => {}
            }
        }
        (rows, missing)
    }

    pub(crate) fn view(&self, vehicle: &Vehicle) -> Result<BaselineView, SetupError> {
        let (rows, missing) = self.rows(vehicle, &BTreeSet::new());
        let changes: Vec<_> = rows.iter().map(SetupRow::change).collect();
        let plan = plan_on(vehicle.sysid, &vehicle.current, &changes)?;
        let view = SetupPlanView::of(&plan, &rows);
        let blocked = if vehicle.support() != MetadataSupport::Supported {
            Some(BaselineBlock::NotEditable)
        } else if !missing.is_empty() {
            Some(BaselineBlock::MissingParameters)
        } else if view.rows.iter().any(|row| row.safety) {
            Some(BaselineBlock::SafetyRows)
        } else {
            None
        };
        Ok(BaselineView {
            summary: self.summary(),
            plan_digest: view.plan_digest,
            rows: view.rows,
            blocked,
        })
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BaselineApplyBody {
    pub baseline_id: String,
    /// The `plan_digest` of the baseline as the wizard preview listed it.
    pub plan_digest: String,
}

/// Writes the previewed baseline rows as one parameter batch. Refused when the vehicle does not
/// match the baseline, lacks one of its parameters, or a safety parameter differs, before the
/// digest is compared.
#[utoipa::path(post, path = "/vehicles/{sysid}/baseline/apply",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = BaselineApplyBody,
    responses((status = 200, body = SetupApplied)))]
pub(crate) async fn baseline_apply(
    actor: Actor,
    State(setup): State<crate::wizard::Setup>,
    Path(sysid): Path<u8>,
    Json(body): Json<BaselineApplyBody>,
) -> Result<Json<SetupApplied>, SetupError> {
    let vehicle = setup.vehicle(sysid)?;
    let baseline = candidates(&vehicle)
        .into_iter()
        .find(|baseline| baseline.id == body.baseline_id)
        .ok_or_else(|| SetupError::BaselineNotMatched(body.baseline_id.clone()))?;
    let (rows, missing) = baseline.rows(&vehicle, &BTreeSet::new());
    if !missing.is_empty() {
        return Err(SetupError::BaselineParametersMissing(missing));
    }
    let safety: Vec<String> = rows
        .iter()
        .filter(|row| is_safety_param(row.name()))
        .map(|row| row.name().to_owned())
        .collect();
    if !safety.is_empty() {
        return Err(SetupError::BaselineHasSafetyRows(safety));
    }
    let mut context = Map::new();
    context.insert("baseline_id".to_owned(), json!(baseline.id));
    context.insert("baseline_digest".to_owned(), json!(baseline.digest));
    let source = Source {
        site: GuardSite::BaselineApply,
        kind: BASELINE_APPLY,
        context,
    };
    let changes = rows.iter().map(SetupRow::change).collect();
    setup
        .write(&vehicle, source, changes, body.plan_digest, false, actor)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shipped_baseline_reads_and_names_bank_parameters() {
        let baselines = baselines();
        assert_eq!(baselines.len(), FILES.len());
        for baseline in baselines {
            assert_eq!(baseline.digest.len(), 64, "{}", baseline.id);
            assert!(!baseline.series.is_empty(), "{}", baseline.id);
            assert!(!baseline.matching.parameters.is_empty(), "{}", baseline.id);
            for name in baseline.parameters.keys() {
                assert!(ops_api::ParamName::new(name).is_some(), "{name}");
            }
        }
    }
}
