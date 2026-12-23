//! Mission templates (spec MIS-45): a run of ordinary commands saved with a reference point, and
//! inserted into a plan at another point. Inserting moves every position by its local north and
//! east offset from the reference point, gives the steps fresh ids, and rewrites jump targets to
//! them. The inserted steps are ordinary plan steps; the plan check is the only gate to upload.

pub mod http;

use serde::{Deserialize, Serialize};
use simi_http::Actor;
use simi_store::Store;
use utoipa::ToSchema;

use crate::plan::{PlanPoint, PlanStep};

/// Every non-intent step is at least one mission item, so a longer template never fits.
pub const MAX_TEMPLATE_STEPS: usize = 750;

/// The farthest a template's point may be from its anchor, horizontally.
pub const MAX_TEMPLATE_RADIUS_M: f64 = 10_000.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MissionTemplate {
    pub steps: Vec<PlanStep>,
    /// The reference point the steps' positions are offsets from.
    pub anchor: PlanPoint,
}

/// A template's key: 32 lowercase hex digits, made by the server.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, ToSchema)]
#[schema(value_type = String, pattern = "^[0-9a-f]{32}$")]
pub struct TemplateKey(String);

impl TemplateKey {
    pub fn parse(text: &str) -> Option<TemplateKey> {
        let _ = text;
        todo!()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct StoredMissionTemplate {
    pub key: TemplateKey,
    pub name: String,
    pub revision: u32,
    pub updated_by: String,
    /// Unix milliseconds.
    pub updated_at: i64,
    pub template: MissionTemplate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateProblemCode {
    Empty,
    TooManySteps,
    DuplicateStepId,
    IntentStep,
    AmslAltitude,
    NeedsPosition,
    InvalidPosition,
    JumpOutside,
    TooFar,
    InvalidAnchor,
}

/// One thing wrong with a template. `step_index` is `null` for the template as a whole.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TemplateProblem {
    pub code: TemplateProblemCode,
    pub step_index: Option<usize>,
    pub params: serde_json::Map<String, serde_json::Value>,
}

/// An anchor outside WGS84 range, or not finite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidAnchor;

#[derive(Debug, Clone, PartialEq)]
pub enum TemplateError {
    UnknownTemplate,
    /// Another write changed the template since `base_revision`. Nothing changed.
    RevisionConflict {
        current: u32,
    },
    InvalidTemplate(Vec<TemplateProblem>),
    InvalidName,
    InvalidAnchor,
    Storage,
}

/// Every problem of a template, or nothing.
pub fn check(template: &MissionTemplate) -> Result<(), Vec<TemplateProblem>> {
    let _ = template;
    todo!()
}

/// The template's steps moved to `anchor`, with fresh ids.
pub fn instantiate(
    template: &MissionTemplate,
    anchor: PlanPoint,
) -> Result<Vec<PlanStep>, InvalidAnchor> {
    let _ = (template, anchor);
    todo!()
}

#[derive(Clone)]
pub struct Templates {
    store: Store,
}

impl Templates {
    pub fn new(store: Store) -> Templates {
        Templates { store }
    }

    /// Every template, by name then key.
    pub async fn list(&self) -> Result<Vec<StoredMissionTemplate>, TemplateError> {
        let _ = &self.store;
        todo!()
    }

    pub async fn create(
        &self,
        name: String,
        template: MissionTemplate,
        actor: Actor,
    ) -> Result<StoredMissionTemplate, TemplateError> {
        let _ = (&self.store, name, template, actor);
        todo!()
    }

    /// Saves the next revision, if `base_revision` is still the current one.
    pub async fn update(
        &self,
        key: TemplateKey,
        base_revision: u32,
        name: String,
        template: MissionTemplate,
        actor: Actor,
    ) -> Result<StoredMissionTemplate, TemplateError> {
        let _ = (&self.store, key, base_revision, name, template, actor);
        todo!()
    }

    pub async fn delete(&self, key: TemplateKey, actor: Actor) -> Result<(), TemplateError> {
        let _ = (&self.store, key, actor);
        todo!()
    }

    /// The current revision's steps moved to `anchor`.
    pub async fn instantiate(
        &self,
        key: TemplateKey,
        anchor: PlanPoint,
    ) -> Result<Vec<PlanStep>, TemplateError> {
        let _ = (&self.store, key, anchor);
        todo!()
    }
}
