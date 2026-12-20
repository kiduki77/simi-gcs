//! The rollouts and jobs the app stream shows, published as they change (DEP-25).

use crate::views::{JobView, RolloutSummary};

/// Open rollouts and the newest finished ones, with all their jobs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeployBook {
    pub rollouts: Vec<RolloutSummary>,
    pub jobs: Vec<JobView>,
}
