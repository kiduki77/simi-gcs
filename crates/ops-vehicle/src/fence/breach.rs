//! Spec OPS-16, A-6: the GCS breach watch, one per vehicle actor. Advisory; the vehicle's own
//! fence decides. A breach rises the moment a fresh sample is on the wrong side of the real
//! boundary and clears only once a sample is 3 m back inside the legal side, so GPS jitter at the
//! boundary does not flap it. Without a fresh sample nothing changes: an unknown or stale
//! position never clears a breach.

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_api::{Breach, ClearReason, FenceName, PositionBasis, Sysid};
use simi_geo::{LonLat, to_utmk};

use super::clamp::plausible;
use super::{Fence, Fences, Margin};

#[derive(Debug, Clone, PartialEq)]
pub enum BreachEvent {
    Breached(Breach),
    Cleared {
        fence: FenceName,
        reason: ClearReason,
    },
}

/// The open breaches of one vehicle, each with the fence as it was when it rose.
#[derive(Debug, Clone, Default)]
pub struct BreachWatch {
    open: BTreeMap<FenceName, (Arc<Fence>, Breach)>,
}

impl BreachWatch {
    /// By fence name.
    pub fn breaches(&self) -> Vec<Breach> {
        self.open
            .values()
            .map(|(_, breach)| breach.clone())
            .collect()
    }

    /// A fresh position sample. Ignored while the registry is unread or when the sample cannot be
    /// a real fix.
    pub fn observe(
        &mut self,
        sysid: Sysid,
        basis: PositionBasis,
        fences: &Fences,
        events: &mut Vec<BreachEvent>,
    ) {
        let Fences::Loaded(set) = fences else {
            return;
        };
        if !plausible(&basis.position) {
            return;
        }
        let p = to_utmk(LonLat {
            lon: basis.position.lon_deg,
            lat: basis.position.lat_deg,
        });
        for fence in set.iter().filter(|fence| fence.applies_to.includes(sysid)) {
            if self.open.contains_key(&fence.name) {
                if !fence.in_band(p, Margin::BreachClear) {
                    self.open.remove(&fence.name);
                    events.push(BreachEvent::Cleared {
                        fence: fence.name.clone(),
                        reason: ClearReason::Returned,
                    });
                }
            } else if fence.breached_at(p) {
                let breach = Breach {
                    fence: fence.name.clone(),
                    kind: fence.kind,
                    basis,
                    distance_m: fence.polygon.boundary_distance(p),
                };
                self.open
                    .insert(fence.name.clone(), (Arc::clone(fence), breach.clone()));
                events.push(BreachEvent::Breached(breach));
            }
        }
    }

    /// The registry changed. A breach of a fence that is gone, no longer applies, or has a new
    /// zone clears; the next sample judges the new zone. An unread registry changes nothing.
    pub fn fences_changed(&mut self, sysid: Sysid, fences: &Fences, events: &mut Vec<BreachEvent>) {
        let Fences::Loaded(set) = fences else {
            return;
        };
        self.open.retain(|name, (kept, _)| {
            let reason = match set.get(name) {
                None => Some(ClearReason::FenceRemoved),
                Some(now) if !now.applies_to.includes(sysid) => Some(ClearReason::FenceRemoved),
                Some(now) if !now.same_zone(kept) => Some(ClearReason::FenceRedefined),
                Some(now) => {
                    *kept = Arc::clone(now);
                    None
                }
            };
            if let Some(reason) = reason {
                events.push(BreachEvent::Cleared {
                    fence: name.clone(),
                    reason,
                });
            }
            reason.is_none()
        });
    }
}
