//! Airspace check and upload policy (spec MIS-37, appendix C-6).
//!
//! [`judge`] reads an expanded path against the V-World airspace layers kept in `gcs.db` (MIS-36).
//! A point inside a zone, or a straight stretch that meets one, is a [`ZoneHit`]. The test is
//! horizontal, on the UTM-K plane, and coming within [`SAFETY_BUFFER_M`] counts. A loiter is the
//! disc it circles. The stretches are every one the vehicle may fly, found by one walk over the
//! items (the `flight` module): in order, through jumps and chains of jumps whatever their counts,
//! and past a takeoff an airborne copter climbs on the spot for. A return to launch flies to home
//! and to every place the vehicle may return to once the push lands ([`ExpandedPath::returns`]),
//! and the flight after it leaves each of them. Every zone reaches from the ground to unlimited
//! height: its altitude labels are parsed and shown ([`VerticalLimits`]) but never narrow a hit,
//! because the label formats are not all confirmed against live V-World data yet.
//!
//! **Coverage.** Hits alone never mean clear. A path is [`Coverage::Verified`] only when every
//! blocking layer is kept complete and fresh in regions whose boxes hold the whole path, widened
//! by every loiter's radius and the buffer. A layer never fetched, partial, stale or dated by an
//! untrusted clock leaves it [`Coverage::Unverified`], and so does a blocking zone whose geometry
//! cannot be read, a way out of or back to an unknown home, a return whose targets are unknown, a
//! loiter of unknown radius, or a command this check does not know. Every cause is reported. No
//! feature in an unchecked place says nothing.
//!
//! **Policy.** [`decide`] passes a blocking hit only with an approval [`Permit`] and an unverified
//! path only with the operator's explicit acknowledgement. Any operator may give either. The
//! [`AirspaceRecord`] goes to the upload record, and an override goes to the audit with the actor
//! and the vehicle's sysid ([`AirspaceRecord::audit`]).

use std::collections::{BTreeMap, BTreeSet};

use axum::http::StatusCode;
use ops_api::Permit;
use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use simi_geo::{LonLat, Utmk, to_utmk};
use simi_http::{Actor, DomainError, EventKind, Params, record_audit};
use simi_mavlink::WireItem;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use simi_store::StoreError;
use simi_store::rusqlite::{self, Transaction};
use utoipa::ToSchema;

use crate::expand::Expanded;
use crate::flight::{Flight, Place, Step};
use crate::plan::{PlanPoint, StepRef};
use crate::safety::rtl::MAX_RETURN_LINES;
use crate::safety::{ReturnTarget, ReturnTargets, TargetKind};
use crate::terrain_follow::item_lonlat;
use crate::validate::{PlanIssue, PlanIssueCode};
use crate::vworld::layers::{LAYERS, LayerKind, VworldLayer, layers_of};
use crate::vworld::store::{FeatureRow, FetchStatus, LayerFetch, RegionRow, SpatialStore};
use crate::vworld::{Bbox, Freshness, freshness};

/// The audit row of an upload that passed a blocking zone with a permit or unverified airspace
/// with the operator's acknowledgement.
// `setting` is the only constructor that refuses to proceed without its audit row, which an
// override needs.
pub const AIRSPACE_OVERRIDE: EventKind = EventKind::setting("ops.mission.airspace_override");

/// How near a zone a path may pass before it meets the zone, and how far inside a region's box
/// it must stay. A straight stretch on the lon/lat plane and on UTM-K part by a few metres on a
/// long stretch, so a path that close to an edge fails safe.
pub const SAFETY_BUFFER_M: f64 = 5.0;

const FEET_TO_M: f64 = 0.3048;
/// The fewest metres in a degree of latitude, and in a degree of longitude at the equator. Both
/// make a distance in degrees no shorter than the metres it stands for.
const MIN_M_PER_DEG_LAT: f64 = 110_574.0;
const M_PER_DEG_LON_EQUATOR: f64 = 111_320.0;

/// What a vehicle flies: from `start` (its home, when known) through the positions of `items`,
/// and on a return to launch back to `start` or to any of `returns`.
#[derive(Debug, Clone, Copy)]
pub struct ExpandedPath<'a> {
    /// The vehicle's home, where a return to launch may fly besides `returns`. `None` when unknown:
    /// every stretch from it or back to it is then unchecked, a takeoff point included, because
    /// ArduCopter climbs wherever it stands. A plan check that assumes a launch passes it here.
    /// The path is taken to start on the ground: upload refuses a vehicle that is or may be
    /// airborne, and arming sets the home where the vehicle stands.
    pub start: Option<PlanPoint>,
    pub items: &'a [Expanded],
    /// Where a return to launch may go besides `start`.
    pub returns: ReturnTo<'a>,
}

/// The return targets an upload's safety read found, or none read.
#[derive(Debug, Clone, Copy)]
pub enum ReturnTo<'a> {
    /// Every target the vehicle may return to once the push lands. Its
    /// [`TargetKind::Home`] is not used: home is [`ExpandedPath::start`].
    Read(&'a ReturnTargets),
    Unread,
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
    /// stretch through it starts from. `null` for the start, or a stretch leaving a return target
    /// (`return_to` names it).
    #[serde(serialize_with = "step_json")]
    #[schema(value_type = Option<Object>)]
    pub step: Option<StepRef>,
    /// The index in [`ExpandedPath::items`] that `step` names.
    pub point_index: Option<usize>,
    /// The return target the stretch that meets the zone flies to or leaves. `null` when it
    /// meets no return target.
    pub return_to: Option<TargetKind>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Coverage {
    Verified {
        /// The oldest fetch the judgement used. Unix milliseconds.
        oldest_fetch: i64,
    },
    Unverified {
        /// Every cause, never empty.
        reasons: Vec<UnverifiedReason>,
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
    /// The home is unknown, and the path leaves it or returns to it, so that stretch is not
    /// checked. Also when a `DO_SET_HOME` moves the home a return to launch flies to, or a
    /// `DO_LAND_START` may turn the return into a landing sequence.
    HomeUnknown,
    /// The path returns, and where it may return to besides home is not known: the targets were
    /// not read, one has no position, or there are too many stretches to them.
    ReturnUnknown,
    /// A loiter has no radius of its own of 1 m or more. ArduCopter 4.x then circles at the
    /// radius of a circle it flew before, which no parameter shows. Its centre is checked at the
    /// largest own radius of the mission's loiters, the likeliest radius kept.
    LoiterRadiusUnknown {
        point_index: usize,
    },
    /// An item this check cannot follow: a command it does not know (with a position or not),
    /// one that hands the vehicle to something else such as `NAV_GUIDED_ENABLE` or
    /// `NAV_SCRIPT_TIME`, a loiter without a position, which circles wherever the vehicle is, or
    /// a jump to no item. The vehicle may fly anywhere from it.
    UnknownCommand {
        point_index: usize,
        /// The MAVLink command number.
        command: u32,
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
        let digits = (1..=3).contains(&level.len()) && level.bytes().all(|b| b.is_ascii_digit());
        return level
            .parse()
            .ok()
            .filter(|_| digits)
            .map(|level| VerticalBound::FlightLevel { level });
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
/// milliseconds, `None` when the clock could not be read). A return to launch is judged as a
/// flight to [`ExpandedPath::start`] and to every target in [`ExpandedPath::returns`].
pub async fn judge(
    path: &ExpandedPath<'_>,
    store: &SpatialStore,
    max_age_days: u32,
    now: Option<i64>,
) -> Result<AirspaceVerdict, StoreError> {
    let route = Route::of(path);
    let Some(bbox) = route.bbox() else {
        let mut reasons = route.unknowns;
        reasons.push(UnverifiedReason::NoData);
        return Ok(AirspaceVerdict {
            hits: Vec::new(),
            coverage: Coverage::Unverified { reasons },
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
    /// Indexes in `stops`: every stretch of [`Flight`] between two stops, ordered by where it
    /// starts.
    legs: Vec<(usize, usize)>,
    /// What the path leaves unchecked whatever the data.
    unknowns: Vec<UnverifiedReason>,
}

/// Where a zone hit is placed: the item it names, and the return target of its stretch.
struct Meeting {
    item: Option<(usize, StepRef)>,
    target: Option<TargetKind>,
}

struct Stop {
    at: LonLat,
    plane: Utmk,
    /// The index in the path's items and its step. `None` for the start.
    item: Option<(usize, StepRef)>,
    /// The radius of the circle a loiter flies about `at`. 0 for any other stop.
    radius_m: f64,
    /// The return target this stop is. `None` for home and every item.
    target: Option<TargetKind>,
}

impl Route {
    fn of(path: &ExpandedPath<'_>) -> Route {
        let flight = Flight::of(path.items);
        let mut unknowns = Vec::new();
        let mut stops: Vec<Stop> = path
            .start
            .map(|p| {
                stop(
                    LonLat {
                        lon: p.lon_deg,
                        lat: p.lat_deg,
                    },
                    None,
                    0.0,
                )
            })
            .into_iter()
            .collect();
        let mut stop_at = BTreeMap::new();
        if path.start.is_some() {
            stop_at.insert(Place::Home, 0);
        }
        let mission_radius_m = path
            .items
            .iter()
            .filter_map(|expanded| own_loiter_radius(&expanded.item))
            .fold(0.0, f64::max);
        for (index, step) in flight.steps.iter().enumerate() {
            let item = &path.items[index].item;
            match step {
                Step::Fly | Step::Takeoff => {
                    let radius_m = match (is_loiter(item.command), own_loiter_radius(item)) {
                        (false, _) => 0.0,
                        (true, Some(own)) => own,
                        (true, None) => {
                            unknowns
                                .push(UnverifiedReason::LoiterRadiusUnknown { point_index: index });
                            mission_radius_m
                        }
                    };
                    stop_at.insert(Place::Item(index), stops.len());
                    stops.push(stop(
                        item_lonlat(item),
                        Some((index, path.items[index].from.clone())),
                        radius_m,
                    ));
                }
                Step::Unknown => unknowns.push(UnverifiedReason::UnknownCommand {
                    point_index: index,
                    command: item.command as u32,
                }),
                Step::Return | Step::Jump { .. } | Step::Stay => {}
            }
        }
        let legs = flight
            .legs
            .iter()
            .filter_map(|leg| Some((*stop_at.get(&leg.from)?, *stop_at.get(&leg.to)?)))
            .collect();
        let mut route = Route {
            stops,
            legs,
            unknowns,
        };
        if flight.legs.iter().any(|leg| leg.to == Place::Home) {
            match path.returns {
                ReturnTo::Read(read) => route.add_return_targets(&flight, &stop_at, read),
                ReturnTo::Unread => route.unknowns.push(UnverifiedReason::ReturnUnknown),
            }
        }
        let returns = flight.steps.contains(&Step::Return);
        let moves_home = path.items.iter().any(|expanded| {
            matches!(
                expanded.item.command,
                MavCmd::MAV_CMD_DO_SET_HOME | MavCmd::MAV_CMD_DO_LAND_START
            )
        });
        let touches_home = flight.legs.iter().any(|leg| leg.from == Place::Home);
        if path.start.is_none() && touches_home || returns && moves_home {
            route.unknowns.push(UnverifiedReason::HomeUnknown);
        }
        route
    }

    /// Adds every placed target of `read` but home as a stop after the items, and every stretch a
    /// return may fly with it: from each place that flies home to each target, and from each
    /// target to each place a return goes on to, or to home and every other target when that is a
    /// return again. A target without a position, or more stretches than [`MAX_RETURN_LINES`],
    /// leaves the return [`UnverifiedReason::ReturnUnknown`]; past the limit nothing is added.
    fn add_return_targets(
        &mut self,
        flight: &Flight,
        stop_at: &BTreeMap<Place, usize>,
        read: &ReturnTargets,
    ) {
        let others: Vec<&ReturnTarget> = read
            .candidates
            .iter()
            .filter(|target| target.kind != TargetKind::Home)
            .collect();
        let placed: Vec<&ReturnTarget> = others
            .iter()
            .copied()
            .filter(|target| target.at.lon_deg.is_finite() && target.at.lat_deg.is_finite())
            .collect();
        let home = stop_at.get(&Place::Home).copied();
        let to_home: BTreeSet<usize> = flight
            .legs
            .iter()
            .filter(|leg| leg.to == Place::Home)
            .filter_map(|leg| stop_at.get(&leg.from).copied())
            .collect();
        let mut after = BTreeSet::new();
        let mut returns_again = false;
        for (index, step) in flight.steps.iter().enumerate() {
            if *step != Step::Return {
                continue;
            }
            for (place, _) in flight.reached(index + 1) {
                match place {
                    Place::Home => returns_again = true,
                    item => after.extend(stop_at.get(&item).copied()),
                }
            }
        }
        let onward = if returns_again {
            placed.len().saturating_sub(1) + usize::from(home.is_some())
        } else {
            0
        };
        let lines = (to_home.len() + after.len() + onward).saturating_mul(placed.len());
        let too_many = lines > MAX_RETURN_LINES;
        if too_many || placed.len() < others.len() {
            self.unknowns.push(UnverifiedReason::ReturnUnknown);
        }
        if too_many {
            return;
        }
        let first = self.stops.len();
        self.stops.extend(placed.iter().map(|target| Stop {
            target: Some(target.kind),
            ..stop(
                LonLat {
                    lon: target.at.lon_deg,
                    lat: target.at.lat_deg,
                },
                None,
                0.0,
            )
        }));
        let targets = first..self.stops.len();
        for t in targets.clone() {
            self.legs.extend(to_home.iter().map(|&from| (from, t)));
            self.legs.extend(after.iter().map(|&to| (t, to)));
            if returns_again {
                self.legs.extend(home.map(|home| (t, home)));
                self.legs.extend(
                    targets
                        .clone()
                        .filter(|&other| other != t)
                        .map(|other| (t, other)),
                );
            }
        }
        self.legs.sort_unstable();
        self.legs.dedup();
    }

    fn bbox(&self) -> Option<Bbox> {
        self.stops
            .iter()
            .map(|stop| {
                let (dlon, dlat) = pad_deg(stop.at.lat, reach(stop));
                Bbox {
                    west: stop.at.lon - dlon,
                    south: stop.at.lat - dlat,
                    east: stop.at.lon + dlon,
                    north: stop.at.lat + dlat,
                }
            })
            .reduce(Bbox::union)
    }

    fn judge(
        &self,
        regions: &[RegionRow],
        features: &[FeatureRow],
        max_age_days: u32,
        now: Option<i64>,
    ) -> AirspaceVerdict {
        let mut hits = Vec::new();
        let mut reasons = self.unknowns.clone();
        for row in features {
            let Some(layer) = LAYERS.iter().find(|layer| layer.id == row.layer) else {
                continue;
            };
            let Some(zone) = zone_polygons(&row.geometry) else {
                tracing::warn!(
                    layer = layer.id,
                    feature_id = row.feature_id,
                    "zone unreadable"
                );
                if layer.kind == LayerKind::AirspaceBlocking {
                    reasons.push(UnverifiedReason::UnreadableZone {
                        layer: row.layer.clone(),
                        feature_id: row.feature_id.clone(),
                    });
                }
                continue;
            };
            if let Some(meeting) = self.first_meeting(&zone) {
                hits.push(zone_hit(layer, row, meeting));
            }
        }
        let coverage = match self.coverage(regions, max_age_days, now) {
            Ok(oldest_fetch) if reasons.is_empty() => Coverage::Verified { oldest_fetch },
            Ok(_) => Coverage::Unverified { reasons },
            Err(gaps) => {
                reasons.extend(gaps);
                Coverage::Unverified { reasons }
            }
        };
        AirspaceVerdict { hits, coverage }
    }

    /// By where the stretches start, where the first stretch that meets the zone does: a stop
    /// inside it or the stretch's start, with the return target it flies to or leaves. A stop no
    /// stretch reaches is checked too.
    fn first_meeting(&self, zone: &[Vec<Vec<Utmk>>]) -> Option<Meeting> {
        let inside = |stop: &Stop| {
            zone.iter()
                .any(|polygon| covers(polygon, stop.plane, reach(stop)))
        };
        let at = |stop: &Stop, target: Option<TargetKind>| Meeting {
            item: stop.item.clone(),
            target,
        };
        self.legs
            .iter()
            .find_map(|&(a, b)| {
                let (a, b) = (&self.stops[a], &self.stops[b]);
                if inside(a) {
                    Some(at(a, a.target))
                } else if inside(b) {
                    Some(match b.target {
                        Some(target) => at(a, Some(target)),
                        None => at(b, None),
                    })
                } else {
                    zone.iter()
                        .any(|polygon| crosses(polygon, a, b))
                        .then(|| at(a, b.target.or(a.target)))
                }
            })
            .or_else(|| {
                self.stops
                    .iter()
                    .find(|stop| inside(stop))
                    .map(|stop| at(stop, stop.target))
            })
    }

    /// The oldest fetch judged, or every reason the blocking layers leave the path unchecked.
    fn coverage(
        &self,
        regions: &[RegionRow],
        max_age_days: u32,
        now: Option<i64>,
    ) -> Result<i64, Vec<UnverifiedReason>> {
        let Some(bbox) = self.bbox() else {
            return Err(vec![UnverifiedReason::NoData]);
        };
        let meeting: Vec<&RegionRow> = regions
            .iter()
            .filter(|r| r.bbox.west <= bbox.east && bbox.west <= r.bbox.east)
            .filter(|r| r.bbox.south <= bbox.north && bbox.south <= r.bbox.north)
            .collect();
        if meeting.is_empty() {
            return Err(vec![UnverifiedReason::NoData]);
        }
        let mut oldest_fetch = i64::MAX;
        let mut gaps = Vec::new();
        for layer in layers_of(LayerKind::AirspaceBlocking) {
            let mut kept = Vec::new();
            let mut refused = Vec::new();
            for region in &meeting {
                match passable(layer, region.fetches.get(layer.id), max_age_days, now) {
                    Ok(fetched_at) => kept.push((region.bbox, fetched_at)),
                    Err(reason) if !refused.contains(&reason) => refused.push(reason),
                    Err(_) => {}
                }
            }
            let boxes: Vec<Bbox> = kept.iter().map(|(bbox, _)| *bbox).collect();
            if self.inside_boxes(&boxes) {
                oldest_fetch = kept.iter().fold(oldest_fetch, |o, (_, at)| o.min(*at));
            } else if refused.is_empty() {
                if !gaps.contains(&UnverifiedReason::NoData) {
                    gaps.push(UnverifiedReason::NoData);
                }
            } else {
                gaps.extend(refused);
            }
        }
        if gaps.is_empty() {
            Ok(oldest_fetch)
        } else {
            Err(gaps)
        }
    }

    /// Every stop and every stretch, widened by its reach, lies inside the union of `boxes`.
    fn inside_boxes(&self, boxes: &[Bbox]) -> bool {
        let stops = (0..self.stops.len()).all(|s| self.hull_inside(&[s], boxes));
        stops
            && self
                .legs
                .iter()
                .all(|&(a, b)| self.hull_inside(&[a, b], boxes))
    }

    /// The hull of the boxes around `stops`, each `reach` out on every side, lies inside the
    /// union of `boxes`. Between two neighbouring breakpoints the boxes spanning the slab are
    /// fixed and the hull's lowest and highest points lie at the slab's ends, so checking each
    /// slab's ends is exact.
    fn hull_inside(&self, stops: &[usize], boxes: &[Bbox]) -> bool {
        let corners: Vec<LonLat> = stops
            .iter()
            .flat_map(|&s| {
                let at = self.stops[s].at;
                let (dlon, dlat) = pad_deg(at.lat, reach(&self.stops[s]));
                [(-1.0, -1.0), (-1.0, 1.0), (1.0, -1.0), (1.0, 1.0)].map(|(x, y)| LonLat {
                    lon: at.lon + x * dlon,
                    lat: at.lat + y * dlat,
                })
            })
            .collect();
        let west = corners.iter().map(|c| c.lon).fold(f64::INFINITY, f64::min);
        let east = corners
            .iter()
            .map(|c| c.lon)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut xs: Vec<f64> = corners
            .iter()
            .map(|c| c.lon)
            .chain(boxes.iter().flat_map(|bbox| [bbox.west, bbox.east]))
            .filter(|x| (west..=east).contains(x))
            .collect();
        xs.sort_by(f64::total_cmp);
        xs.dedup();
        let lat_range = |x: f64| {
            let mut range = (f64::INFINITY, f64::NEG_INFINITY);
            for (i, p) in corners.iter().enumerate() {
                for q in &corners[i..] {
                    let (lo, hi) = (p.lon.min(q.lon), p.lon.max(q.lon));
                    if x < lo || hi < x {
                        continue;
                    }
                    let lat = if hi == lo {
                        p.lat
                    } else {
                        p.lat + (x - p.lon) / (q.lon - p.lon) * (q.lat - p.lat)
                    };
                    range = (range.0.min(lat), range.1.max(lat));
                }
            }
            range
        };
        xs.windows(2).all(|slab| {
            let (x0, x1) = (slab[0], slab[1]);
            let ((south0, north0), (south1, north1)) = (lat_range(x0), lat_range(x1));
            let (south, north) = (south0.min(south1), north0.max(north1));
            let mut spans: Vec<(f64, f64)> = boxes
                .iter()
                .filter(|bbox| bbox.west <= x0 && x1 <= bbox.east)
                .map(|bbox| (bbox.south, bbox.north))
                .collect();
            spans.sort_by(|p, q| p.0.total_cmp(&q.0));
            let mut reached = south;
            for (from, to) in spans {
                if from > reached {
                    break;
                }
                reached = reached.max(to);
            }
            reached >= north
        })
    }
}

fn is_loiter(command: MavCmd) -> bool {
    use MavCmd::*;
    matches!(
        command,
        MAV_CMD_NAV_LOITER_TIME
            | MAV_CMD_NAV_LOITER_TURNS
            | MAV_CMD_NAV_LOITER_UNLIM
            | MAV_CMD_NAV_LOITER_TO_ALT
    )
}

/// The radius a loiter gives itself, when it gives one of 1 m or more. A negative radius only
/// turns the other way. ArduCopter keeps the radius in whole metres, so under 1 m it is 0.
pub(crate) fn own_loiter_radius(item: &WireItem) -> Option<f64> {
    use MavCmd::*;
    let own = match item.command {
        MAV_CMD_NAV_LOITER_TIME | MAV_CMD_NAV_LOITER_TURNS | MAV_CMD_NAV_LOITER_UNLIM => {
            item.params[2]
        }
        MAV_CMD_NAV_LOITER_TO_ALT => item.params[1],
        _ => return None,
    };
    let own = f64::from(own).abs();
    (own.is_finite() && own >= 1.0).then_some(own)
}

/// How near a zone the stop comes, and how far inside a region's box it must stay.
fn reach(stop: &Stop) -> f64 {
    stop.radius_m + SAFETY_BUFFER_M
}

/// `m` as degrees of longitude and of latitude at `lat`, never shorter than `m`.
fn pad_deg(lat: f64, m: f64) -> (f64, f64) {
    let dlat = m / MIN_M_PER_DEG_LAT;
    let dlon = m / (M_PER_DEG_LON_EQUATOR * (lat.abs() + dlat).to_radians().cos());
    (dlon, dlat)
}

fn stop(at: LonLat, item: Option<(usize, StepRef)>, radius_m: f64) -> Stop {
    Stop {
        at,
        plane: to_utmk(at),
        item,
        radius_m,
        target: None,
    }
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

fn zone_hit(layer: &VworldLayer, row: &FeatureRow, meeting: Meeting) -> ZoneHit {
    let (zone_name, limits) = zone_labels(layer, row);
    ZoneHit {
        layer: layer.id,
        kind: layer.kind,
        zone_name,
        feature_id: row.feature_id.clone(),
        limits,
        point_index: meeting.item.as_ref().map(|(index, _)| *index),
        step: meeting.item.map(|(_, step)| step),
        return_to: meeting.target,
    }
}

/// The zone's label and its floor and ceiling, as its layer names them.
fn zone_labels(layer: &VworldLayer, row: &FeatureRow) -> (Option<String>, VerticalLimits) {
    let properties: Value = serde_json::from_str(&row.properties).unwrap_or(Value::Null);
    let text = |key: Option<&'static str>| -> Option<String> {
        let value = properties.get(key?)?.as_str()?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let bound = |key: Option<&'static str>| match text(key) {
        Some(label) => parse_bound(&label),
        None => VerticalBound::Unknown { label: None },
    };
    let limits = VerticalLimits {
        lower: bound(layer.properties.lower_limit),
        upper: bound(layer.properties.upper_limit),
    };
    (text(layer.properties.zone_name), limits)
}

/// The box [`judge`] reads zones in for `path`: every place it stops, with
/// [`SAFETY_BUFFER_M`] and each loiter's radius around it.
pub(crate) fn path_bbox(path: &ExpandedPath<'_>) -> Option<Bbox> {
    Route::of(path).bbox()
}

/// A kept zone in the box [`judge`] reads for a path, whole.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ZoneShape {
    pub layer: &'static str,
    pub feature_id: String,
    pub name: Option<String>,
    /// A blocking layer's zone: crossing it needs an approval number.
    pub blocking: bool,
    /// The outer ring of each of its polygons, without the closing point.
    pub outlines: Vec<Vec<LonLat>>,
    pub limits: VerticalLimits,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ZonesNear {
    Found(Vec<ZoneShape>),
    /// More than the limit. `zones` is how many were read before stopping.
    TooMany {
        zones: usize,
    },
}

/// Every kept airspace zone in the box [`judge`] reads for `path`, or [`ZonesNear::TooMany`]
/// past `max`: never a cut list. A zone whose geometry cannot be read is left out; [`judge`]
/// already counts a blocking one as unverified coverage.
pub(crate) async fn zones_near(
    path: &ExpandedPath<'_>,
    store: &SpatialStore,
    max: usize,
) -> Result<ZonesNear, StoreError> {
    let Some(bbox) = path_bbox(path) else {
        return Ok(ZonesNear::Found(Vec::new()));
    };
    let mut rows = Vec::new();
    for kind in [LayerKind::AirspaceBlocking, LayerKind::AirspaceAdvisory] {
        let (found, truncated) = store.features(kind, bbox, max + 1).await?;
        rows.extend(found);
        if truncated || rows.len() > max {
            return Ok(ZonesNear::TooMany { zones: rows.len() });
        }
    }
    let zones = rows
        .iter()
        .filter_map(|row| {
            let layer = LAYERS.iter().find(|layer| layer.id == row.layer)?;
            let outlines = zone_rings(&row.geometry)?
                .into_iter()
                .filter_map(|polygon| polygon.into_iter().next())
                .collect();
            let (name, limits) = zone_labels(layer, row);
            Some(ZoneShape {
                layer: layer.id,
                feature_id: row.feature_id.clone(),
                name,
                blocking: layer.kind == LayerKind::AirspaceBlocking,
                outlines,
                limits,
            })
        })
        .collect();
    Ok(ZonesNear::Found(zones))
}

/// A GeoJSON `Polygon` or `MultiPolygon` as polygons of rings on the UTM-K plane. `None` when it
/// is neither, or a position is not two finite numbers, or a ring has under three vertices.
fn zone_polygons(geometry: &str) -> Option<Vec<Vec<Vec<Utmk>>>> {
    let zone = zone_rings(geometry)?;
    Some(
        zone.into_iter()
            .map(|polygon| {
                polygon
                    .into_iter()
                    .map(|ring| ring.into_iter().map(to_utmk).collect())
                    .collect()
            })
            .collect(),
    )
}

/// [`zone_polygons`] in lon/lat.
fn zone_rings(geometry: &str) -> Option<Vec<Vec<Vec<LonLat>>>> {
    let geometry: Value = serde_json::from_str(geometry).ok()?;
    let coordinates = geometry.get("coordinates")?.as_array()?;
    let polygons: Vec<&Value> = match geometry.get("type")?.as_str()? {
        "Polygon" => vec![geometry.get("coordinates")?],
        "MultiPolygon" => coordinates.iter().collect(),
        _ => return None,
    };
    let zone: Vec<Vec<Vec<LonLat>>> = polygons
        .into_iter()
        .map(|polygon| polygon.as_array()?.iter().map(ring).collect())
        .collect::<Option<_>>()?;
    (!zone.is_empty() && zone.iter().all(|polygon| !polygon.is_empty())).then_some(zone)
}

fn ring(positions: &Value) -> Option<Vec<LonLat>> {
    let mut ring: Vec<LonLat> = positions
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
                valid.then_some(at)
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

/// Inside the polygon (outer ring and holes, even-odd) or within `reach` metres of any of its
/// rings.
fn covers(polygon: &[Vec<Utmk>], p: Utmk, reach: f64) -> bool {
    let mut inside = false;
    for ring in polygon {
        for (a, b) in edges(ring) {
            if distance_to_segment(p, a, b) <= reach {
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

/// The stretch from `a` to `b`, the hull of their discs of [`reach`], meets a ring of the polygon.
/// With neither end inside, that is the only way it can meet a point inside.
fn crosses(polygon: &[Vec<Utmk>], a: &Stop, b: &Stop) -> bool {
    let (ra, rb) = (reach(a), reach(b));
    polygon.iter().any(|ring| {
        edges(ring).any(|(p, q)| {
            if ra == rb {
                segments_meet(a.plane, b.plane, p, q, ra)
            } else {
                tapered_meets(a.plane, ra, b.plane, rb, p, q)
            }
        })
    })
}

/// The hull of the disc of radius `ra` about `a` and of radius `rb` about `b` meets the segment
/// from `p` to `q`. The distance to the segment less the radius is convex along the stretch, so a
/// ternary search finds its least value.
fn tapered_meets(a: Utmk, ra: f64, b: Utmk, rb: f64, p: Utmk, q: Utmk) -> bool {
    let gap = |t: f64| {
        let at = Utmk {
            x: a.x + t * (b.x - a.x),
            y: a.y + t * (b.y - a.y),
        };
        distance_to_segment(at, p, q) - (ra + t * (rb - ra))
    };
    let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
    for _ in 0..100 {
        let (m1, m2) = (lo + (hi - lo) / 3.0, hi - (hi - lo) / 3.0);
        if gap(m1) <= gap(m2) {
            hi = m2;
        } else {
            lo = m1;
        }
    }
    gap(lo).min(gap(0.0)).min(gap(1.0)) <= 0.0
}

/// The two segments cross or come within `reach`. Two segments that do not cross are nearest at
/// an end of one of them.
fn segments_meet(a: Utmk, b: Utmk, p: Utmk, q: Utmk, reach: f64) -> bool {
    let (d1, d2) = (orient(p, q, a), orient(p, q, b));
    let (d3, d4) = (orient(a, b, p), orient(a, b, q));
    if d1 * d2 < 0.0 && d3 * d4 < 0.0 {
        return true;
    }
    distance_to_segment(a, p, q) <= reach
        || distance_to_segment(b, p, q) <= reach
        || distance_to_segment(p, a, b) <= reach
        || distance_to_segment(q, a, b) <= reach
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
        if let Coverage::Unverified { reasons } = &self.coverage {
            issues.extend(reasons.iter().map(|reason| {
                PlanIssue::new(PlanIssueCode::AirspaceUnverified, None, None, json!(reason))
            }));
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
        "return_to": hit.return_to,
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
    /// Acknowledged by the operator: the airspace could not be checked, for these reasons. Empty
    /// when it was checked.
    pub unverified: Vec<UnverifiedReason>,
    /// The oldest fetch judged, when the airspace was checked. Unix milliseconds.
    pub data_fetched_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AirspaceRefusal {
    /// The path meets these blocking zones and no permit was given.
    Prohibited { zones: Vec<ZoneHit> },
    /// The airspace could not be checked, for these reasons, and the operator did not
    /// acknowledge it.
    Unverified { reasons: Vec<UnverifiedReason> },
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
        Coverage::Verified { oldest_fetch } => (Vec::new(), Some(*oldest_fetch)),
        Coverage::Unverified { reasons } if unverified_ack => (reasons.clone(), None),
        Coverage::Unverified { reasons } => {
            return Err(AirspaceRefusal::Unverified {
                reasons: reasons.clone(),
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
        self.permit.is_some() || !self.unverified.is_empty()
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
            AirspaceRefusal::Unverified { reasons } => json!({ "reasons": reasons }),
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
mod flown;
#[cfg(test)]
mod return_tests;
#[cfg(test)]
mod tests;
