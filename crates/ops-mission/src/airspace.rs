//! Airspace check and upload policy (spec MIS-37, appendix C-6).
//!
//! [`judge`] reads an expanded path against the V-World airspace layers kept in `gcs.db` (MIS-36).
//! A point inside a zone, or a straight stretch that meets one, is a [`ZoneHit`]. The test is
//! horizontal, on the UTM-K plane, and a touch counts. Every zone reaches from the ground to
//! unlimited height: its altitude labels are parsed and shown ([`VerticalLimits`]) but never narrow
//! a hit, because the label formats are not all confirmed against live V-World data yet.
//!
//! **Coverage.** Hits alone never mean clear. A path is [`Coverage::Verified`] only when every
//! blocking layer is kept complete and fresh in regions whose boxes hold the whole path. A layer
//! never fetched, partial, stale or dated by an untrusted clock leaves it
//! [`Coverage::Unverified`], and so does a blocking zone whose geometry cannot be read. No feature
//! in an unchecked place says nothing.
//!
//! **Policy.** [`decide`] passes a blocking hit only with an approval [`Permit`] and an unverified
//! path only with the operator's explicit acknowledgement. Any operator may give either. The
//! [`AirspaceRecord`] goes to the upload record, and an override goes to the audit with the actor
//! and the vehicle's sysid ([`AirspaceRecord::audit`]).

use std::collections::BTreeSet;

use axum::http::StatusCode;
use ops_api::Permit;
use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use simi_geo::polygon::TOUCH_M;
use simi_geo::{LonLat, Spans, Utmk, to_utmk};
use simi_http::{Actor, DomainError, EventKind, Params, record_audit};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use simi_store::StoreError;
use simi_store::rusqlite::{self, Transaction};
use utoipa::ToSchema;

use crate::expand::Expanded;
use crate::plan::{PlanPoint, StepRef};
use crate::terrain_follow::{item_lonlat, moves_vehicle};
use crate::validate::{PlanIssue, PlanIssueCode};
use crate::vworld::layers::{LAYERS, LayerKind, VworldLayer, layers_of};
use crate::vworld::store::{FeatureRow, FetchStatus, LayerFetch, RegionRow, SpatialStore};
use crate::vworld::{Bbox, Freshness, freshness};

/// The audit row of an upload that passed a blocking zone with a permit or unverified airspace
/// with the operator's acknowledgement.
pub const AIRSPACE_OVERRIDE: EventKind = EventKind::setting("ops.mission.airspace_override");

const FEET_TO_M: f64 = 0.3048;
/// Pads a one-point path to a box the store can search.
const POINT_PAD_DEG: f64 = 1e-6;

/// What a vehicle flies: from `start` (its home, when known) through the positions of `items`.
#[derive(Debug, Clone, Copy)]
pub struct ExpandedPath<'a> {
    pub start: Option<PlanPoint>,
    pub items: &'a [Expanded],
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AirspaceVerdict {
    /// One per zone met, in the order the path first meets them.
    pub hits: Vec<ZoneHit>,
    pub coverage: Coverage,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ZoneHit {
    pub layer: &'static str,
    pub kind: LayerKind,
    /// The zone's label, such as `RK P73A`. `null` when the layer's name property is unknown.
    pub zone_name: Option<String>,
    pub feature_id: String,
    pub limits: VerticalLimits,
    /// Where the path first meets the zone: the step of a point inside it, or of the point a
    /// stretch through it starts from. `null` for the start.
    #[serde(serialize_with = "step_json")]
    #[schema(value_type = Option<Object>)]
    pub step: Option<StepRef>,
    /// The index in [`ExpandedPath::items`] that `step` names.
    pub point_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Coverage {
    Verified {
        /// The oldest fetch the judgement used. Unix milliseconds.
        oldest_fetch: i64,
    },
    Unverified {
        #[serde(flatten)]
        reason: UnverifiedReason,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum UnverifiedReason {
    /// No kept region holds the whole path, or the path has no position.
    NoData,
    MissingLayer {
        layer: &'static str,
    },
    Stale {
        layer: &'static str,
        fetched_at: i64,
    },
    Partial {
        layer: &'static str,
    },
    /// The PC clock is unreadable or reads before the fetch, so the data's age is unknown.
    ClockUntrusted {
        layer: &'static str,
        fetched_at: i64,
    },
    /// A kept blocking zone whose geometry is not a readable polygon.
    UnreadableZone {
        layer: String,
        feature_id: String,
    },
}

/// A zone's floor and ceiling as its layer labels them.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct VerticalLimits {
    pub lower: VerticalBound,
    pub upper: VerticalBound,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "ref", rename_all = "snake_case")]
pub enum VerticalBound {
    /// `GND` or `SFC`.
    Ground,
    /// `UNL`.
    Unlimited,
    /// Above mean sea level.
    Amsl { m: f64 },
    /// Above ground level.
    Agl { m: f64 },
    /// `FL 095` is level 95, 9 500 ft on the standard pressure setting.
    FlightLevel { level: u16 },
    /// A label this parser does not read, or `null` when the layer has none.
    Unknown { label: Option<String> },
}

/// Reads a V-World altitude label: `UNL`, `GND`, `SFC`, `FL 95`, or a height with its datum such
/// as `10 000 AMSL` or `500FT AGL`. A space or comma may separate thousands. A height without a
/// unit is in feet, as aviation charts give it. A height without a datum is unknown.
pub fn parse_bound(label: &str) -> VerticalBound {
    parse_known(label).unwrap_or_else(|| VerticalBound::Unknown {
        label: Some(label.to_owned()),
    })
}

fn parse_known(label: &str) -> Option<VerticalBound> {
    let upper = label.trim().to_uppercase();
    match upper.as_str() {
        "UNL" | "UNLTD" | "UNLIMITED" => return Some(VerticalBound::Unlimited),
        "GND" | "SFC" => return Some(VerticalBound::Ground),
        _ => {}
    }
    let compact: String = upper.chars().filter(|c| !c.is_whitespace()).collect();
    if let Some(level) = compact.strip_prefix("FL") {
        let all_digits = !level.is_empty() && level.len() <= 3;
        return (all_digits && level.chars().all(|c| c.is_ascii_digit()))
            .then(|| level.parse().ok().map(|level| VerticalBound::FlightLevel { level }))
            .flatten();
    }
    let mut spaced = String::new();
    let mut previous: Option<char> = None;
    for c in upper.chars() {
        let c = if c == ',' { ' ' } else { c };
        if previous.is_some_and(|p| p.is_ascii_digit() != c.is_ascii_digit()) && c != ' ' {
            spaced.push(' ');
        }
        spaced.push(c);
        previous = Some(c);
    }
    let tokens: Vec<&str> = spaced.split_whitespace().collect();
    let digits = tokens
        .iter()
        .take_while(|t| t.chars().all(|c| c.is_ascii_digit()))
        .count();
    let (number, rest) = tokens.split_at(digits);
    let (first, groups) = number.split_first()?;
    if first.len() > 3 && !groups.is_empty() || groups.iter().any(|g| g.len() != 3) {
        return None;
    }
    let value: f64 = number.concat().parse().ok()?;
    let (scale, rest) = match rest {
        ["FT" | "FEET", rest @ ..] => (FEET_TO_M, rest),
        ["M", rest @ ..] => (1.0, rest),
        rest => (FEET_TO_M, rest),
    };
    let m = value * scale;
    match rest {
        ["AMSL" | "MSL"] => Some(VerticalBound::Amsl { m }),
        ["AGL"] => Some(VerticalBound::Agl { m }),
        _ => None,
    }
}

/// Judges `path` against the airspace kept in `store`, aged by `max_age_days` at `now` (Unix
/// milliseconds, `None` when the clock could not be read).
pub async fn judge(
    path: &ExpandedPath<'_>,
    store: &SpatialStore,
    max_age_days: u32,
    now: Option<i64>,
) -> Result<AirspaceVerdict, StoreError> {
    let route = Route::of(path);
    let Some(bbox) = route.bbox() else {
        return Ok(AirspaceVerdict {
            hits: Vec::new(),
            coverage: Coverage::Unverified {
                reason: UnverifiedReason::NoData,
            },
        });
    };
    let regions = store.regions().await?;
    let mut features = Vec::new();
    for kind in [LayerKind::AirspaceBlocking, LayerKind::AirspaceAdvisory] {
        features.extend(store.features(kind, bbox, usize::MAX).await?.0);
    }
    Ok(route.judge(&regions, &features, max_age_days, now))
}

/// The path as stops on both planes and the stretches between them.
struct Route {
    stops: Vec<Stop>,
    /// Indexes in `stops`, in flight order, jumps last.
    legs: Vec<(usize, usize)>,
}

struct Stop {
    at: LonLat,
    plane: Utmk,
    /// The index in the path's items and its step. `None` for the start.
    item: Option<(usize, StepRef)>,
}

impl Route {
    fn of(path: &ExpandedPath<'_>) -> Route {
        let mut stops: Vec<Stop> = path
            .start
            .map(|p| {
                stop(
                    LonLat {
                        lon: p.lon_deg,
                        lat: p.lat_deg,
                    },
                    None,
                )
            })
            .into_iter()
            .collect();
        for (index, expanded) in path.items.iter().enumerate() {
            let item = &expanded.item;
            if moves_vehicle(item.command) && (item.x, item.y) != (0, 0) {
                stops.push(stop(
                    item_lonlat(item),
                    Some((index, expanded.from.clone())),
                ));
            }
        }
        let mut legs: Vec<(usize, usize)> = (1..stops.len()).map(|to| (to - 1, to)).collect();
        for (jump, expanded) in path.items.iter().enumerate() {
            if expanded.item.command != MavCmd::MAV_CMD_DO_JUMP {
                continue;
            }
            let target = expanded.item.params[0] as usize;
            let from = stops
                .iter()
                .rposition(|s| s.item.as_ref().is_some_and(|(i, _)| *i < jump));
            let to = stops
                .iter()
                .position(|s| s.item.as_ref().is_some_and(|(i, _)| *i >= target));
            if let (Some(from), Some(to)) = (from, to) {
                legs.push((from, to));
            }
        }
        Route { stops, legs }
    }

    fn bbox(&self) -> Option<Bbox> {
        let first = self.stops.first()?;
        let mut bbox = Bbox {
            west: first.at.lon - POINT_PAD_DEG,
            south: first.at.lat - POINT_PAD_DEG,
            east: first.at.lon + POINT_PAD_DEG,
            north: first.at.lat + POINT_PAD_DEG,
        };
        for stop in &self.stops {
            bbox = bbox.union(Bbox {
                west: stop.at.lon - POINT_PAD_DEG,
                south: stop.at.lat - POINT_PAD_DEG,
                east: stop.at.lon + POINT_PAD_DEG,
                north: stop.at.lat + POINT_PAD_DEG,
            });
        }
        Some(bbox)
    }

    fn judge(
        &self,
        regions: &[RegionRow],
        features: &[FeatureRow],
        max_age_days: u32,
        now: Option<i64>,
    ) -> AirspaceVerdict {
        let mut hits = Vec::new();
        let mut unreadable = None;
        let mut seen = BTreeSet::new();
        for row in features {
            let Some(layer) = LAYERS.iter().find(|layer| layer.id == row.layer) else {
                continue;
            };
            if !seen.insert((layer.id, row.feature_id.as_str())) {
                continue;
            }
            let Some(zone) = zone_polygons(&row.geometry) else {
                tracing::warn!(layer = layer.id, feature_id = row.feature_id, "zone unreadable");
                if layer.kind == LayerKind::AirspaceBlocking && unreadable.is_none() {
                    unreadable = Some(UnverifiedReason::UnreadableZone {
                        layer: row.layer.clone(),
                        feature_id: row.feature_id.clone(),
                    });
                }
                continue;
            };
            if let Some(first) = self.first_meeting(&zone) {
                hits.push(zone_hit(layer, row, &self.stops[first]));
            }
        }
        let coverage = match unreadable {
            Some(reason) => Coverage::Unverified { reason },
            None => self.coverage(regions, max_age_days, now),
        };
        AirspaceVerdict { hits, coverage }
    }

    /// In flight order, the first stop inside the zone, or the start of the first stretch that
    /// meets it.
    fn first_meeting(&self, zone: &[Vec<Vec<Utmk>>]) -> Option<usize> {
        let inside = |s: usize| zone.iter().any(|polygon| covers(polygon, self.stops[s].plane));
        if self.legs.is_empty() {
            return (!self.stops.is_empty() && inside(0)).then_some(0);
        }
        self.legs.iter().find_map(|&(a, b)| {
            if inside(a) {
                Some(a)
            } else if inside(b) {
                Some(b)
            } else {
                let (pa, pb) = (self.stops[a].plane, self.stops[b].plane);
                zone.iter()
                    .any(|polygon| crosses(polygon, pa, pb))
                    .then_some(a)
            }
        })
    }

    fn coverage(&self, regions: &[RegionRow], max_age_days: u32, now: Option<i64>) -> Coverage {
        let Some(bbox) = self.bbox() else {
            return unverified(UnverifiedReason::NoData);
        };
        let meeting: Vec<&RegionRow> = regions
            .iter()
            .filter(|r| r.bbox.west <= bbox.east && bbox.west <= r.bbox.east)
            .filter(|r| r.bbox.south <= bbox.north && bbox.south <= r.bbox.north)
            .collect();
        if meeting.is_empty() {
            return unverified(UnverifiedReason::NoData);
        }
        let mut oldest_fetch = i64::MAX;
        for layer in layers_of(LayerKind::AirspaceBlocking) {
            let mut kept = Vec::new();
            let mut refused = None;
            for region in &meeting {
                match passable(layer, region.fetches.get(layer.id), max_age_days, now) {
                    Ok(fetched_at) => kept.push((region.bbox, fetched_at)),
                    Err(reason) => {
                        refused.get_or_insert(reason);
                    }
                }
            }
            let boxes: Vec<Bbox> = kept.iter().map(|(bbox, _)| *bbox).collect();
            if !self.inside_boxes(&boxes) {
                return unverified(refused.unwrap_or(UnverifiedReason::NoData));
            }
            oldest_fetch = kept.iter().fold(oldest_fetch, |o, (_, at)| o.min(*at));
        }
        Coverage::Verified { oldest_fetch }
    }

    /// Every stop and every stretch lies inside the union of `boxes`.
    fn inside_boxes(&self, boxes: &[Bbox]) -> bool {
        let stops = self.stops.iter().all(|s| {
            boxes.iter().any(|b| {
                b.west <= s.at.lon && s.at.lon <= b.east && b.south <= s.at.lat && s.at.lat <= b.north
            })
        });
        stops
            && self.legs.iter().all(|&(a, b)| {
                let (a, b) = (self.stops[a].at, self.stops[b].at);
                let covered = boxes
                    .iter()
                    .fold(Spans::empty(), |all, bbox| all.union(&clip(a, b, *bbox)));
                covered.complement().without_shorter_than(1e-9).is_empty()
            })
    }
}

fn stop(at: LonLat, item: Option<(usize, StepRef)>) -> Stop {
    Stop {
        at,
        plane: to_utmk(at),
        item,
    }
}

fn unverified(reason: UnverifiedReason) -> Coverage {
    Coverage::Unverified { reason }
}

/// The fetch time of a layer that may pass: kept, complete and fresh.
fn passable(
    layer: &VworldLayer,
    fetch: Option<&LayerFetch>,
    max_age_days: u32,
    now: Option<i64>,
) -> Result<i64, UnverifiedReason> {
    let Some(fetch) = fetch else {
        return Err(UnverifiedReason::MissingLayer { layer: layer.id });
    };
    let fetched_at = fetch.fetched_at;
    match (fetch.status, freshness(fetched_at, now, max_age_days)) {
        (_, Freshness::ClockUntrusted) => Err(UnverifiedReason::ClockUntrusted {
            layer: layer.id,
            fetched_at,
        }),
        (FetchStatus::Partial, _) => Err(UnverifiedReason::Partial { layer: layer.id }),
        (FetchStatus::Complete, Freshness::Stale) => Err(UnverifiedReason::Stale {
            layer: layer.id,
            fetched_at,
        }),
        (FetchStatus::Complete, Freshness::Fresh) => Ok(fetched_at),
    }
}

/// The part of the segment from `a` to `b`, in degrees, inside `bbox`.
fn clip(a: LonLat, b: LonLat, bbox: Bbox) -> Spans {
    let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
    for (start, delta, min, max) in [
        (a.lon, b.lon - a.lon, bbox.west, bbox.east),
        (a.lat, b.lat - a.lat, bbox.south, bbox.north),
    ] {
        if delta == 0.0 {
            if start < min || start > max {
                return Spans::empty();
            }
            continue;
        }
        let (t0, t1) = ((min - start) / delta, (max - start) / delta);
        lo = lo.max(t0.min(t1));
        hi = hi.min(t0.max(t1));
    }
    Spans::interval(lo, hi)
}

fn zone_hit(layer: &VworldLayer, row: &FeatureRow, stop: &Stop) -> ZoneHit {
    let properties: Value = serde_json::from_str(&row.properties).unwrap_or(Value::Null);
    let text = |key: Option<&'static str>| -> Option<String> {
        let value = properties.get(key?)?.as_str()?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let bound = |key: Option<&'static str>| match text(key) {
        Some(label) => parse_bound(&label),
        None => VerticalBound::Unknown { label: None },
    };
    ZoneHit {
        layer: layer.id,
        kind: layer.kind,
        zone_name: text(layer.properties.zone_name),
        feature_id: row.feature_id.clone(),
        limits: VerticalLimits {
            lower: bound(layer.properties.lower_limit),
            upper: bound(layer.properties.upper_limit),
        },
        step: stop.item.as_ref().map(|(_, step)| step.clone()),
        point_index: stop.item.as_ref().map(|(index, _)| *index),
    }
}

/// A GeoJSON `Polygon` or `MultiPolygon` as polygons of rings on the UTM-K plane. `None` when it
/// is neither, or a position is not two finite numbers, or a ring has under three vertices.
fn zone_polygons(geometry: &str) -> Option<Vec<Vec<Vec<Utmk>>>> {
    let geometry: Value = serde_json::from_str(geometry).ok()?;
    let coordinates = geometry.get("coordinates")?.as_array()?;
    let polygons: Vec<&Value> = match geometry.get("type")?.as_str()? {
        "Polygon" => vec![geometry.get("coordinates")?],
        "MultiPolygon" => coordinates.iter().collect(),
        _ => return None,
    };
    let zone: Vec<Vec<Vec<Utmk>>> = polygons
        .into_iter()
        .map(|polygon| polygon.as_array()?.iter().map(ring).collect())
        .collect::<Option<_>>()?;
    (!zone.is_empty() && zone.iter().all(|polygon| !polygon.is_empty())).then_some(zone)
}

fn ring(positions: &Value) -> Option<Vec<Utmk>> {
    let mut ring: Vec<Utmk> = positions
        .as_array()?
        .iter()
        .map(|position| match position.as_array()?.as_slice() {
            [lon, lat, ..] => {
                let at = LonLat {
                    lon: lon.as_f64()?,
                    lat: lat.as_f64()?,
                };
                let valid = at.lon.is_finite()
                    && at.lat.is_finite()
                    && at.lon.abs() <= 180.0
                    && at.lat.abs() <= 90.0;
                valid.then(|| to_utmk(at))
            }
            _ => None,
        })
        .collect::<Option<_>>()?;
    if ring.len() > 1 && ring.first() == ring.last() {
        ring.pop();
    }
    (ring.len() >= 3).then_some(ring)
}

fn edges(ring: &[Utmk]) -> impl Iterator<Item = (Utmk, Utmk)> + '_ {
    ring.iter()
        .zip(ring.iter().cycle().skip(1))
        .map(|(a, b)| (*a, *b))
}

/// Inside the polygon (outer ring and holes, even-odd) or on any of its rings.
fn covers(polygon: &[Vec<Utmk>], p: Utmk) -> bool {
    let mut inside = false;
    for ring in polygon {
        for (a, b) in edges(ring) {
            if distance_to_segment(p, a, b) <= TOUCH_M {
                return true;
            }
            if (a.y > p.y) != (b.y > p.y) {
                let x = a.x + (p.y - a.y) * (b.x - a.x) / (b.y - a.y);
                if p.x < x {
                    inside = !inside;
                }
            }
        }
    }
    inside
}

/// The segment from `a` to `b` meets a ring of the polygon. With neither end inside, that is
/// the only way it can have a point inside.
fn crosses(polygon: &[Vec<Utmk>], a: Utmk, b: Utmk) -> bool {
    polygon
        .iter()
        .any(|ring| edges(ring).any(|(p, q)| segments_meet(a, b, p, q)))
}

fn segments_meet(a: Utmk, b: Utmk, p: Utmk, q: Utmk) -> bool {
    let (d1, d2) = (orient(p, q, a), orient(p, q, b));
    let (d3, d4) = (orient(a, b, p), orient(a, b, q));
    if d1 * d2 < 0.0 && d3 * d4 < 0.0 {
        return true;
    }
    distance_to_segment(a, p, q) <= TOUCH_M
        || distance_to_segment(b, p, q) <= TOUCH_M
        || distance_to_segment(p, a, b) <= TOUCH_M
        || distance_to_segment(q, a, b) <= TOUCH_M
}

fn orient(a: Utmk, b: Utmk, c: Utmk) -> f64 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn distance_to_segment(p: Utmk, a: Utmk, b: Utmk) -> f64 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let length2 = dx * dx + dy * dy;
    let t = if length2 == 0.0 {
        0.0
    } else {
        (((p.x - a.x) * dx + (p.y - a.y) * dy) / length2).clamp(0.0, 1.0)
    };
    (p.x - (a.x + t * dx)).hypot(p.y - (a.y + t * dy))
}

fn step_json<S: Serializer>(step: &Option<StepRef>, serializer: S) -> Result<S::Ok, S::Error> {
    step.as_ref()
        .map(|step| json!({ "slot": step.slot, "index": step.index }))
        .serialize(serializer)
}

impl AirspaceVerdict {
    /// The plan check's view: a blocking hit is [`PlanIssueCode::AirspaceProhibited`], an advisory
    /// one [`PlanIssueCode::AirspaceAdvisory`], and unverified coverage
    /// [`PlanIssueCode::AirspaceUnverified`].
    pub fn issues(&self) -> Vec<PlanIssue> {
        let mut issues: Vec<PlanIssue> = self
            .hits
            .iter()
            .map(|hit| {
                let code = match hit.kind {
                    LayerKind::AirspaceBlocking => PlanIssueCode::AirspaceProhibited,
                    _ => PlanIssueCode::AirspaceAdvisory,
                };
                let params = zone_json(hit);
                match &hit.step {
                    Some(step) => PlanIssue::at(code, step, params),
                    None => PlanIssue::new(code, None, None, params),
                }
            })
            .collect();
        if let Coverage::Unverified { reason } = &self.coverage {
            issues.push(PlanIssue::new(
                PlanIssueCode::AirspaceUnverified,
                None,
                None,
                json!(reason),
            ));
        }
        issues
    }

    fn blocking(&self) -> Vec<ZoneHit> {
        self.hits
            .iter()
            .filter(|hit| hit.kind == LayerKind::AirspaceBlocking)
            .cloned()
            .collect()
    }
}

fn zone_json(hit: &ZoneHit) -> Value {
    json!({
        "layer": hit.layer,
        "zone_name": hit.zone_name,
        "feature_id": hit.feature_id,
        "limits": hit.limits,
    })
}

/// What upload keeps of the airspace judgement for one vehicle.
#[derive(Debug, Clone, PartialEq)]
pub struct AirspaceRecord {
    pub sysid: u8,
    pub actor: Actor,
    /// Every zone met, blocking and advisory.
    pub zones: Vec<ZoneHit>,
    /// Given and needed: the path meets a blocking zone.
    pub permit: Option<Permit>,
    /// Acknowledged by the operator: the airspace could not be checked, for this reason.
    pub unverified: Option<UnverifiedReason>,
    /// The oldest fetch judged, when the airspace was checked. Unix milliseconds.
    pub data_fetched_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AirspaceRefusal {
    /// The path meets these blocking zones and no permit was given.
    Prohibited { zones: Vec<ZoneHit> },
    /// The airspace could not be checked and the operator did not acknowledge it.
    Unverified { reason: UnverifiedReason },
}

/// Lets the upload go on, or refuses it. A blocking hit needs `permit`, and unverified coverage
/// needs `unverified_ack`. Any operator may give either.
pub fn decide(
    verdict: &AirspaceVerdict,
    permit: Option<&Permit>,
    unverified_ack: bool,
    actor: &Actor,
    sysid: u8,
) -> Result<AirspaceRecord, AirspaceRefusal> {
    let blocking = verdict.blocking();
    let permit = match (blocking.is_empty(), permit) {
        (true, _) => None,
        (false, Some(permit)) => Some(permit.clone()),
        (false, None) => return Err(AirspaceRefusal::Prohibited { zones: blocking }),
    };
    let (unverified, data_fetched_at) = match &verdict.coverage {
        Coverage::Verified { oldest_fetch } => (None, Some(*oldest_fetch)),
        Coverage::Unverified { reason } if unverified_ack => (Some(reason.clone()), None),
        Coverage::Unverified { reason } => {
            return Err(AirspaceRefusal::Unverified {
                reason: reason.clone(),
            });
        }
    };
    Ok(AirspaceRecord {
        sysid,
        actor: actor.clone(),
        zones: verdict.hits.clone(),
        permit,
        unverified,
        data_fetched_at,
    })
}

impl AirspaceRecord {
    /// Whether a permit or an acknowledgement let this upload through.
    pub fn overrides(&self) -> bool {
        self.permit.is_some() || self.unverified.is_some()
    }

    /// The record as the upload record and the audit row keep it.
    pub fn to_json(&self) -> Value {
        json!({
            "sysid": self.sysid,
            "actor": actor_name(&self.actor),
            "zones": self.zones,
            "permit": self.permit.as_ref().map(|permit| json!({
                "number": permit.number(),
                "note": permit.note(),
            })),
            "unverified": self.unverified,
            "data_fetched_at": self.data_fetched_at,
        })
    }

    /// Writes the [`AIRSPACE_OVERRIDE`] audit row in the upload's transaction when a permit or an
    /// acknowledgement let it through. Nothing to write otherwise.
    pub fn audit(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        if !self.overrides() {
            return Ok(());
        }
        record_audit(
            tx,
            &self.actor,
            AIRSPACE_OVERRIDE,
            &format!("/api/ops/v1/vehicles/{}/mission", self.sysid),
            &self.to_json(),
        )
    }
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => username.clone(),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

impl DomainError for AirspaceRefusal {
    fn code(&self) -> &'static str {
        match self {
            AirspaceRefusal::Prohibited { .. } => "airspace_prohibited",
            AirspaceRefusal::Unverified { .. } => "airspace_unverified",
        }
    }

    fn status(&self) -> StatusCode {
        StatusCode::CONFLICT
    }

    fn params(&self) -> Params {
        let value = match self {
            AirspaceRefusal::Prohibited { zones } => {
                json!({ "zones": zones.iter().map(zone_json).collect::<Vec<_>>() })
            }
            AirspaceRefusal::Unverified { reason } => json!(reason),
        };
        match value {
            Value::Object(map) => map,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

#[cfg(test)]
mod tests;
