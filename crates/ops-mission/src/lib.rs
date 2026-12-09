//! Mission planning (spec MIS): the plan document, its expansion to the items one vehicle stores,
//! and the plan check.
//!
//! - [`plan`]: `MissionPlan` v1, the document the screen edits and the library stores.
//! - [`expand`]: one lane of a plan to logical MAVLink items for one firmware.
//! - [`validate`]: every issue of a plan, as data.
//! - [`support`]: which mission commands each firmware accepts.
//! - [`survey`]: the area and split survey planners.
//! - [`separation`]: how close the legs of plans come.
//! - [`http`]: the routes under `/api/ops/v1/missions`.

pub mod expand;
pub mod http;
pub mod plan;
pub mod separation;
pub mod support;
pub mod survey;
pub mod validate;

pub use expand::{Expanded, OrderedMission, expand};
pub use plan::MissionPlan;
pub use validate::{Checks, PlanFence, PlanFences, PlanIssue, PlanIssueCode, validate};
