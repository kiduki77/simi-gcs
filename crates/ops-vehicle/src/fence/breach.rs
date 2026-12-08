//! Spec OPS-16, A-6: the GCS breach watch, one per vehicle actor. Advisory; the vehicle's own
//! fence decides. A breach rises the moment a fresh sample is on the wrong side of the real
//! boundary and clears only once a sample is 3 m back inside the legal side, so GPS jitter at the
//! boundary does not flap it. Without a fresh sample nothing changes: an unknown or stale
//! position never clears a breach. A sample outside the area UTM-K judges (`simi_geo::in_area`)
//! is no sample either: every fence lies inside that area, so a vehicle leaving it crossed a
//! keep-in boundary on samples taken earlier.

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_api::{Breach, ClearReason, FenceName, PositionBasis, Sysid};
use simi_geo::{LonLat, in_area, to_utmk};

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

    /// A fresh position sample. Ignored while the registry is unread, when the sample cannot be
    /// a real fix, or when it lies outside the UTM-K area.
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
        let p = LonLat {
            lon: basis.position.lon_deg,
            lat: basis.position.lat_deg,
        };
        if !plausible(&basis.position) || !in_area(p) {
            return;
        }
        let p = to_utmk(p);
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use ops_api::time::Stamp;
    use ops_api::{FenceKind, Position, Source};
    use simi_geo::{Utmk, ValidPolygon, from_utmk};

    use super::*;
    use crate::fence::{AppliesTo, FenceSet};

    fn centre() -> Utmk {
        to_utmk(LonLat {
            lon: 127.0,
            lat: 37.5,
        })
    }

    fn square(kind: FenceKind, half: f64, applies_to: AppliesTo) -> Fence {
        let c = centre();
        let ring = [(-half, -half), (half, -half), (half, half), (-half, half)]
            .iter()
            .map(|(u, v)| {
                from_utmk(Utmk {
                    x: c.x + u,
                    y: c.y + v,
                })
            })
            .collect();
        Fence::new(
            ops_api::FenceName::new("zone").unwrap(),
            kind,
            ValidPolygon::from_ring(ring).unwrap(),
            applies_to,
            1,
            "test".to_owned(),
            0,
        )
    }

    fn loaded(fence: Option<Fence>) -> Fences {
        Fences::Loaded(Arc::new(FenceSet::new(fence)))
    }

    fn basis(lon: f64, lat: f64) -> PositionBasis {
        PositionBasis {
            position: Position {
                lat_deg: lat,
                lon_deg: lon,
            },
            at: Stamp::now(),
            source: Source::Mavlink,
            gps: None,
        }
    }

    fn sysid() -> Sysid {
        Sysid::new(1).unwrap()
    }

    /// A watch with the keep-out zone breached at its centre.
    fn breached(fence: &Fence) -> BreachWatch {
        let mut watch = BreachWatch::default();
        let mut events = Vec::new();
        watch.observe(
            sysid(),
            basis(127.0, 37.5),
            &loaded(Some(fence.clone())),
            &mut events,
        );
        assert_eq!(watch.breaches().len(), 1);
        watch
    }

    fn cleared_by(watch: &mut BreachWatch, now: &Fences) -> Vec<BreachEvent> {
        let mut events = Vec::new();
        watch.fences_changed(sysid(), now, &mut events);
        events
    }

    fn cleared(reason: ClearReason) -> Vec<BreachEvent> {
        vec![BreachEvent::Cleared {
            fence: ops_api::FenceName::new("zone").unwrap(),
            reason,
        }]
    }

    #[test]
    fn registry_changes_clear_a_breach_with_the_reason_that_fits() {
        let zone = square(FenceKind::KeepOut, 50.0, AppliesTo::All);

        let mut watch = breached(&zone);
        let mut renewed = zone.clone();
        renewed.revision = 2;
        assert!(cleared_by(&mut watch, &loaded(Some(renewed))).is_empty());
        assert_eq!(watch.breaches().len(), 1, "the same zone keeps its breach");

        let mut watch = breached(&zone);
        assert_eq!(
            cleared_by(&mut watch, &loaded(None)),
            cleared(ClearReason::FenceRemoved)
        );

        let mut watch = breached(&zone);
        let elsewhere = AppliesTo::only(BTreeSet::from([Sysid::new(2).unwrap()])).unwrap();
        assert_eq!(
            cleared_by(
                &mut watch,
                &loaded(Some(square(FenceKind::KeepOut, 50.0, elsewhere)))
            ),
            cleared(ClearReason::FenceRemoved)
        );

        let mut watch = breached(&zone);
        assert_eq!(
            cleared_by(
                &mut watch,
                &loaded(Some(square(FenceKind::KeepOut, 60.0, AppliesTo::All)))
            ),
            cleared(ClearReason::FenceRedefined)
        );

        let mut watch = breached(&zone);
        assert_eq!(
            cleared_by(
                &mut watch,
                &loaded(Some(square(FenceKind::KeepIn, 50.0, AppliesTo::All)))
            ),
            cleared(ClearReason::FenceRedefined)
        );

        let mut watch = breached(&zone);
        assert!(cleared_by(&mut watch, &Fences::NotLoaded).is_empty());
        assert_eq!(
            watch.breaches().len(),
            1,
            "an unread registry changes nothing"
        );
    }

    #[test]
    fn a_sample_outside_the_utmk_area_is_no_sample() {
        let field = loaded(Some(square(FenceKind::KeepIn, 50.0, AppliesTo::All)));
        let mut watch = BreachWatch::default();
        let mut events = Vec::new();
        watch.observe(sysid(), basis(55.27, 25.2), &field, &mut events);
        watch.observe(sysid(), basis(0.0, 0.0), &field, &mut events);
        assert!(events.is_empty());

        watch.observe(sysid(), basis(127.01, 37.5), &field, &mut events);
        assert_eq!(
            watch.breaches().len(),
            1,
            "outside the field, inside the area"
        );
        watch.observe(sysid(), basis(55.27, 25.2), &field, &mut events);
        assert_eq!(watch.breaches().len(), 1, "never cleared from abroad");
    }
}
