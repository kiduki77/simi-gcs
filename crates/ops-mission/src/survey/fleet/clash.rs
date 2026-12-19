//! Separation between the vehicles' flights: the pairs of stretches that break it, the facts that
//! explain a refusal (old `survey_separation_clash.py`), and the time separation of survey
//! stretches when the line spacing is narrower than the horizontal minimum (old
//! `boundary_time_separation.py`). A pair breaks separation when it is under both the horizontal
//! and the vertical minimum, as `separation` judges legs.

use serde_json::{Map, Value, json};

use super::dynamics::Xyz;
use super::geom::{Frame, Xy, line_distance, py_round, xy};
use super::layers::survey_span;
use crate::separation::{SeparationMinimum, closest, segments};

/// What a stretch of a flight is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SegmentKind {
    Survey,
    Climb,
    Descent,
    Transit,
    /// Another vehicle's takeoff column.
    Pad,
}

impl SegmentKind {
    fn name(self) -> &'static str {
        match self {
            Self::Survey => "survey",
            Self::Climb => "climb",
            Self::Descent => "descent",
            Self::Transit => "transit",
            Self::Pad => "pad",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Clash {
    pub(crate) a: usize,
    pub(crate) a_kind: SegmentKind,
    pub(crate) b: usize,
    pub(crate) b_kind: SegmentKind,
    pub(crate) horizontal_m: f64,
    pub(crate) vertical_m: f64,
    pub(crate) at: Xy,
}

fn span(prof: &[Xyz], alt: f64) -> (usize, usize) {
    let (first, last) = survey_span(prof, alt);
    (first - 1, last + 1)
}

fn kind(i: usize, first: usize, last: usize) -> SegmentKind {
    if i == first {
        SegmentKind::Climb
    } else if i + 1 == last {
        SegmentKind::Descent
    } else if first < i && i + 1 < last {
        SegmentKind::Survey
    } else {
        SegmentKind::Transit
    }
}

fn geom(a: Xyz, b: Xyz) -> Vec<Xy> {
    if a.p == b.p {
        vec![a.p]
    } else {
        vec![a.p, b.p]
    }
}

fn midpoint(g1: &[Xy], g2: &[Xy]) -> (f64, Xy) {
    let (d, p, q) = line_distance(g1, g2);
    (d, xy((p.x + q.x) / 2.0, (p.y + q.y) / 2.0))
}

/// Every clash, in the old order: stretches below their own layer passing another's takeoff
/// column first, then pairs of stretches. With `allow_survey_pairs` survey stretches and their
/// climbs and descents are not compared with each other; time separates them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn clashes(
    profiles: &[Vec<Xyz>],
    layers: &[f64],
    homes: &[Xy],
    alt: f64,
    h_min: f64,
    v_min: f64,
    allow_survey_pairs: bool,
    mut on_clash: impl FnMut(Clash) -> bool,
) {
    let spans: Vec<(usize, usize)> = profiles.iter().map(|p| span(p, alt)).collect();
    for (d, prof) in profiles.iter().enumerate() {
        let (first, last) = spans[d];
        for (i, w) in prof.windows(2).enumerate() {
            let (a, b) = (w[0], w[1]);
            let low = a.z.min(b.z);
            if low >= layers[d] - 1e-6 {
                continue;
            }
            let seg = geom(a, b);
            for (e, &home) in homes.iter().enumerate() {
                if e == d || low - layers[e] >= v_min {
                    continue;
                }
                let (horizontal, at) = midpoint(&seg, &[home]);
                if horizontal < h_min {
                    let clash = Clash {
                        a: d,
                        a_kind: kind(i, first, last),
                        b: e,
                        b_kind: SegmentKind::Pad,
                        horizontal_m: horizontal,
                        vertical_m: 0.0f64.max(low - layers[e]),
                        at,
                    };
                    if !on_clash(clash) {
                        return;
                    }
                }
            }
        }
    }
    struct Part {
        line: Vec<Xy>,
        lo: f64,
        hi: f64,
        survey: bool,
        kind: SegmentKind,
    }
    let groups: Vec<Vec<Part>> = profiles
        .iter()
        .zip(&spans)
        .map(|(prof, &(first, last))| {
            let run: Vec<Xy> = prof[first + 1..last].iter().map(|q| q.p).collect();
            let mut parts = vec![Part {
                line: if run.len() > 1 {
                    run.clone()
                } else {
                    vec![run[0]]
                },
                lo: alt,
                hi: alt,
                survey: true,
                kind: SegmentKind::Survey,
            }];
            for (i, w) in prof.windows(2).enumerate() {
                if first < i && i + 1 < last {
                    continue;
                }
                parts.push(Part {
                    line: geom(w[0], w[1]),
                    lo: w[0].z.min(w[1].z),
                    hi: w[0].z.max(w[1].z),
                    survey: first <= i && i < last,
                    kind: kind(i, first, last),
                });
            }
            parts
        })
        .collect();
    for da in 0..groups.len() {
        for db in da + 1..groups.len() {
            for p1 in &groups[da] {
                for p2 in &groups[db] {
                    if allow_survey_pairs && p1.survey && p2.survey {
                        continue;
                    }
                    let vertical = 0.0f64.max(p2.lo - p1.hi).max(p1.lo - p2.hi);
                    if vertical >= v_min {
                        continue;
                    }
                    let (horizontal, at) = midpoint(&p1.line, &p2.line);
                    if horizontal < h_min {
                        let clash = Clash {
                            a: da,
                            a_kind: p1.kind,
                            b: db,
                            b_kind: p2.kind,
                            horizontal_m: horizontal,
                            vertical_m: vertical,
                            at,
                        };
                        if !on_clash(clash) {
                            return;
                        }
                    }
                }
            }
        }
    }
}

pub(crate) fn has_clash(
    profiles: &[Vec<Xyz>],
    layers: &[f64],
    homes: &[Xy],
    alt: f64,
    h_min: f64,
    v_min: f64,
    allow_survey_pairs: bool,
) -> bool {
    let mut found = false;
    clashes(
        profiles,
        layers,
        homes,
        alt,
        h_min,
        v_min,
        allow_survey_pairs,
        |_| {
            found = true;
            false
        },
    );
    found
}

/// How deep a clash goes (0 to 1): the lesser shortfall, since meeting either minimum clears it.
fn penetration(clash: &Clash, h_min: f64, v_min: f64) -> f64 {
    ((h_min - clash.horizontal_m) / h_min).min((v_min - clash.vertical_m) / v_min)
}

/// How badly one combination breaks separation: pairs of stretches that clash, and the deepest.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NearMiss {
    pub(crate) pairs: usize,
    pub(crate) worst: Clash,
    depth: f64,
}

impl NearMiss {
    pub(crate) fn better_than(&self, other: Option<&NearMiss>) -> bool {
        other.is_none_or(|o| (self.pairs, self.depth) < (o.pairs, o.depth))
    }
}

/// `None` without a clash, or as soon as it has more pairs than `beat`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn near_miss(
    profiles: &[Vec<Xyz>],
    layers: &[f64],
    homes: &[Xy],
    alt: f64,
    h_min: f64,
    v_min: f64,
    allow_survey_pairs: bool,
    beat: Option<&NearMiss>,
) -> Option<NearMiss> {
    let mut seen: Vec<(usize, SegmentKind, usize, SegmentKind)> = Vec::new();
    let mut worst: Option<Clash> = None;
    let mut depth = -1.0;
    let mut beaten = false;
    clashes(
        profiles,
        layers,
        homes,
        alt,
        h_min,
        v_min,
        allow_survey_pairs,
        |clash| {
            let pair = (clash.a, clash.a_kind, clash.b, clash.b_kind);
            if !seen.contains(&pair) {
                seen.push(pair);
            }
            if let Some(beat) = beat
                && seen.len() > beat.pairs
            {
                beaten = true;
                return false;
            }
            let d = penetration(&clash, h_min, v_min);
            if d > depth {
                worst = Some(clash);
                depth = d;
            }
            true
        },
    );
    if beaten {
        return None;
    }
    worst.map(|worst| NearMiss {
        pairs: seen.len(),
        worst,
        depth,
    })
}

pub(crate) fn clash_facts(
    clash: &Clash,
    names: &[String],
    frame: &Frame,
    h_min: f64,
    v_min: f64,
) -> Map<String, Value> {
    let ll = frame.lonlat(clash.at);
    let mut facts = Map::new();
    facts.insert("clash_a".into(), json!(names[clash.a]));
    facts.insert("clash_a_kind".into(), json!(clash.a_kind.name()));
    facts.insert("clash_b".into(), json!(names[clash.b]));
    facts.insert("clash_b_kind".into(), json!(clash.b_kind.name()));
    facts.insert(
        "clash_horizontal_m".into(),
        json!(py_round(clash.horizontal_m, 1)),
    );
    facts.insert(
        "clash_vertical_m".into(),
        json!(py_round(clash.vertical_m, 1)),
    );
    facts.insert("needed_horizontal_m".into(), json!(h_min));
    facts.insert("needed_vertical_m".into(), json!(v_min));
    facts.insert("clash_lat".into(), json!(ll.lat));
    facts.insert("clash_lon".into(), json!(ll.lon));
    facts
}

/// How long the earlier vehicle has left a shared stretch before the later one arrives, at worst.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BoundaryTiming {
    pub(crate) first: usize,
    pub(crate) second: usize,
    /// Negative when the two may overlap.
    pub(crate) worst_gap_s: f64,
    pub(crate) ok: bool,
    pub(crate) at: Xy,
}

/// Flight time estimate error, launch spread and the gap that must remain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TimeMargin {
    pub(crate) speed_error: f64,
    pub(crate) launch_spread_s: f64,
    pub(crate) min_gap_s: f64,
}

impl Default for TimeMargin {
    fn default() -> Self {
        // Ground speed swings 30 % with wind.
        TimeMargin {
            speed_error: 0.3,
            launch_spread_s: 120.0,
            min_gap_s: 60.0,
        }
    }
}

struct SpanSegment {
    line: Vec<Xy>,
    t0: f64,
    t1: f64,
    z0: f64,
    z1: f64,
}

fn span_segments(profile: &[Xyz], times: &[f64], span: (usize, usize)) -> Vec<SpanSegment> {
    let (first, last) = span;
    (first..last)
        .map(|i| {
            let (a, b) = (profile[i], profile[i + 1]);
            SpanSegment {
                line: geom(a, b),
                t0: times[i],
                t1: times[i + 1],
                z0: a.z.min(b.z),
                z1: a.z.max(b.z),
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn boundary_timing(
    index_a: usize,
    profile_a: &[Xyz],
    times_a: &[f64],
    span_a: (usize, usize),
    index_b: usize,
    profile_b: &[Xyz],
    times_b: &[f64],
    span_b: (usize, usize),
    h_min: f64,
    v_min: f64,
    margin: TimeMargin,
) -> Option<BoundaryTiming> {
    let seg_a = span_segments(profile_a, times_a, span_a);
    let seg_b = span_segments(profile_b, times_b, span_b);
    if seg_a.is_empty() || seg_b.is_empty() {
        return None;
    }
    let (mut a_lo, mut b_lo) = (f64::INFINITY, f64::INFINITY);
    let (mut a_hi, mut b_hi) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    let mut at: Option<Xy> = None;
    for a in &seg_a {
        for b in &seg_b {
            if line_distance(&a.line, &b.line).0 > h_min - 1e-9 {
                continue;
            }
            if 0.0f64.max(b.z0 - a.z1).max(a.z0 - b.z1) >= v_min {
                continue;
            }
            a_lo = a_lo.min(a.t0);
            a_hi = a_hi.max(a.t1);
            b_lo = b_lo.min(b.t0);
            b_hi = b_hi.max(b.t1);
            if at.is_none() {
                at = Some(centroid(&a.line));
            }
        }
    }
    let at = at?;
    let (e, spread) = (margin.speed_error, margin.launch_spread_s);
    let a_first = (1.0 - e) * b_lo - (1.0 + e) * a_hi - spread;
    let b_first = (1.0 - e) * a_lo - (1.0 + e) * b_hi - spread;
    Some(if a_first >= b_first {
        BoundaryTiming {
            first: index_a,
            second: index_b,
            worst_gap_s: a_first,
            ok: a_first >= margin.min_gap_s,
            at,
        }
    } else {
        BoundaryTiming {
            first: index_b,
            second: index_a,
            worst_gap_s: b_first,
            ok: b_first >= margin.min_gap_s,
            at,
        }
    })
}

fn centroid(line: &[Xy]) -> Xy {
    match line {
        [p] => *p,
        [a, b] => xy((a.x + b.x) / 2.0, (a.y + b.y) / 2.0),
        _ => line[0],
    }
}

/// The closest approach of two legs, measured on UTM-K as the separation check measures plans.
pub(crate) struct Approach {
    pub(crate) a: usize,
    pub(crate) b: usize,
    pub(crate) horizontal_m: f64,
    pub(crate) vertical_m: f64,
    pub(crate) at: simi_geo::LonLat,
    pub(crate) conflict: bool,
}

pub(crate) fn leg_approach(
    a: usize,
    leg_a: &[Xyz],
    b: usize,
    leg_b: &[Xyz],
    frame: &Frame,
    minimum: SeparationMinimum,
) -> Option<Approach> {
    let points = |leg: &[Xyz]| -> Vec<(simi_geo::Utmk, Option<f64>)> {
        leg.iter()
            .map(|q| (frame.absolute(q.p), Some(q.z)))
            .collect()
    };
    if leg_a.is_empty() || leg_b.is_empty() {
        return None;
    }
    let found = closest(
        &segments(&points(leg_a)),
        &segments(&points(leg_b)),
        minimum,
    )?;
    Some(Approach {
        a,
        b,
        horizontal_m: found.horizontal,
        vertical_m: found.vertical,
        at: simi_geo::from_utmk(found.at),
        conflict: found.conflict,
    })
}
