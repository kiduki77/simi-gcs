//! Deploy rollouts, jobs and each vehicle's AI state as app stream frames (spec DEP-25):
//! `deploy` `rollout`, `deploy` `job` and `deploy` `vehicle_ai`, once each on connect and again
//! whenever one changes.

#![allow(dead_code, reason = "G5-27 scaffolding; the app stream wires these in")]

use std::sync::Arc;

use axum::extract::ws::Message;
use fleet_deploy::DeployBook;
use fleet_models::VehicleFacts;
use futures_util::stream::BoxStream;
use tokio::sync::watch;

/// One vehicle's open deploy job and the cached slots of each workload it runs.
#[derive(Debug, Clone, PartialEq)]
pub struct VehicleAiFrame {
    pub sysid: u8,
    pub job: Option<VehicleJobRef>,
    /// `never`, `no_companion`, `too_old`, `unreadable` or `seen`.
    pub observed: &'static str,
    pub observed_at: Option<i64>,
    pub workloads: Vec<WorkloadSlots>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VehicleJobRef {
    pub job_id: String,
    pub rollout_id: String,
    pub kind: String,
    pub state: String,
    pub word: Option<String>,
    pub hold: Option<String>,
    pub activation_hold: Option<String>,
    pub cancel: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkloadSlots {
    pub workload: String,
    pub active: Option<SlotRef>,
    pub previous: Option<SlotRef>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SlotRef {
    pub release_digest: String,
    pub model_id: Option<String>,
    pub version: Option<String>,
}

/// Every registered vehicle's frame, by sysid.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VehicleAiBook {
    pub vehicles: Vec<VehicleAiFrame>,
}

/// Each vehicle's frame from the deploy book and the cached capability reports `facts` holds,
/// read every second.
pub fn vehicle_ai_book(
    _deploy: watch::Receiver<DeployBook>,
    _facts: Arc<dyn VehicleFacts>,
) -> watch::Receiver<VehicleAiBook> {
    todo!("G5-27 vehicle AI book")
}

/// The `deploy` frames of one connection: every rollout, job and vehicle once, then each one
/// that changed.
pub fn deploy_messages(
    _book: watch::Receiver<DeployBook>,
    _vehicle_ai: watch::Receiver<VehicleAiBook>,
) -> BoxStream<'static, Message> {
    todo!("G5-27 deploy frames")
}

#[cfg(test)]
#[path = "deploy_feed_tests.rs"]
mod tests;
