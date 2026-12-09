//! Area survey (spec MIS-09): parallel sweep lines over the polygon, flown back and forth, as the
//! old `plan_area_survey`.

use serde::Serialize;
use serde_json::json;
use simi_geo::{Utmk, ValidPolygon};
use utoipa::ToSchema;

use super::{
    AreaSurvey, LineSegment, MAX_PHOTOS, Overlap, SurveyHeight, SurveyLines, SurveyPattern,
    area_polygon, basis_of, intent_of, issue, photo_points, plan_point, relative, resolve,
    route_length,
};
use crate::plan::{SurveyCamera, SurveyIntent};
use crate::validate::{MAX_MISSION_ITEMS, PlanIssue, PlanIssueCode};

/// Lines run this far past the area on both ends before they are clipped to it.
const LINE_MARGIN_M: f64 = 1.0;
/// Projection noise (about 1e-9 m) at a whole multiple of the spacing must not count one more line.
const LINE_COUNT_EPS: f64 = 1e-9;

/// One stretch of sweep line `line` (from 0) on UTM-K, `a` at its lower along-line end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SweepSegment {
    pub line: usize,
    pub a: Utmk,
    pub b: Utmk,
}

/// A planned area survey and the plan step that flies it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlannedSurvey {
    pub lines: SurveyLines,
    /// Ready to put in a plan as `MissionIntent::Survey`.
    pub intent: SurveyIntent,
}

/// The sweep lines over `polygon`, `spacing_m` apart, heading `angle_deg` clockwise from north.
/// Lines are spread evenly so both edges are covered: the spacing flown is at most the one asked.
/// Each line holds its stretches inside the polygon in along-line order; a line that misses the
/// polygon is empty. Flat: altitude is set by the caller, so a terrain-following planner reads the
/// same lines.
pub fn sweep(
    polygon: &ValidPolygon,
    spacing_m: f64,
    angle_deg: f64,
) -> Result<Vec<Vec<SweepSegment>>, PlanIssue> {
    let theta = angle_deg.to_radians();
    let (sin_t, cos_t) = (theta.sin(), theta.cos());
    let along = |p: Utmk| p.x * sin_t + p.y * cos_t;
    let across = |p: Utmk| p.x * cos_t - p.y * sin_t;
    let plane = polygon.plane();
    let (mut umin, mut umax) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut vmin, mut vmax) = (f64::INFINITY, f64::NEG_INFINITY);
    for &p in plane {
        umin = umin.min(along(p));
        umax = umax.max(along(p));
        vmin = vmin.min(across(p));
        vmax = vmax.max(across(p));
    }
    let span_v = vmax - vmin;
    let count = if span_v <= spacing_m / 2.0 {
        0
    } else {
        ((span_v / spacing_m - LINE_COUNT_EPS).ceil() as usize).max(1)
    };
    // Bounded before any clipping; the spacing may be tiny.
    if count.saturating_mul(2) > MAX_MISSION_ITEMS {
        return Err(too_large(count.saturating_mul(2)));
    }
    let offsets: Vec<f64> = match count {
        0 => Vec::new(),
        1 => vec![vmin + span_v / 2.0],
        _ => {
            let first = vmin + spacing_m / 2.0;
            let last = vmax - spacing_m / 2.0;
            let step = (last - first) / (count - 1) as f64;
            (0..count).map(|k| first + k as f64 * step).collect()
        }
    };
    let point = |u: f64, v: f64| Utmk {
        x: u * sin_t + v * cos_t,
        y: u * cos_t - v * sin_t,
    };
    let (u_lo, u_hi) = (umin - LINE_MARGIN_M, umax + LINE_MARGIN_M);
    Ok(offsets
        .iter()
        .enumerate()
        .map(|(line, &v)| {
            let (start, end) = (point(u_lo, v), point(u_hi, v));
            let at = |t: f64| Utmk {
                x: start.x + t * (end.x - start.x),
                y: start.y + t * (end.y - start.y),
            };
            polygon
                .inside_spans(start, end)
                .intervals()
                .iter()
                .map(|&(t0, t1)| SweepSegment {
                    line,
                    a: at(t0),
                    b: at(t1),
                })
                .collect()
        })
        .collect())
}

fn too_large(count: usize) -> PlanIssue {
    issue(
        PlanIssueCode::SurveyTooLarge,
        json!({ "count": count, "max": MAX_MISSION_ITEMS }),
    )
}

/// The survey over `polygon` at `alt_m` above home: lines `line_spacing_m` apart, flown back and
/// forth, and a photo every `photo_distance_m` when given.
pub fn plan_survey(
    polygon: &ValidPolygon,
    alt_m: f64,
    line_spacing_m: f64,
    angle_deg: f64,
    photo_distance_m: Option<f64>,
) -> Result<SurveyLines, PlanIssue> {
    let lines = sweep(polygon, line_spacing_m, angle_deg)?;
    let mut ordered: Vec<SweepSegment> = Vec::new();
    for (k, line) in lines.iter().enumerate() {
        if k % 2 == 1 {
            ordered.extend(line.iter().rev().map(|s| SweepSegment {
                line: s.line,
                a: s.b,
                b: s.a,
            }));
        } else {
            ordered.extend(line.iter().copied());
        }
    }
    if ordered.is_empty() {
        return Err(issue(PlanIssueCode::SurveyZeroCoverage, json!({})));
    }
    // Capture on and off are items too.
    let items = ordered.len() * 2 + if photo_distance_m.is_some() { 2 } else { 0 };
    if items > MAX_MISSION_ITEMS {
        return Err(too_large(items));
    }
    let route: Vec<Utmk> = ordered.iter().flat_map(|s| [s.a, s.b]).collect();
    let photos = match photo_distance_m {
        None => Vec::new(),
        Some(distance_m) => {
            let count = (route_length(&route) / distance_m).floor() + 1.0;
            if count > MAX_PHOTOS as f64 {
                return Err(issue(
                    PlanIssueCode::SurveyTooManyPhotos,
                    json!({ "count": count, "max": MAX_PHOTOS }),
                ));
            }
            photo_points(&route, distance_m)
        }
    };
    let mut numbers = vec![0u32; lines.len()];
    let mut total = 0;
    for (k, line) in lines.iter().enumerate() {
        if !line.is_empty() {
            total += 1;
            numbers[k] = total;
        }
    }
    Ok(SurveyLines {
        alt: relative(alt_m),
        line_spacing_m,
        photo_distance_m,
        line_total: total,
        segments: ordered
            .iter()
            .map(|s| LineSegment {
                line: numbers[s.line],
                from: plan_point(s.a),
                to: plan_point(s.b),
            })
            .collect(),
        photos: photos.into_iter().map(plan_point).collect(),
        footprint: None,
    })
}

/// The survey a nadir `camera` flies over `polygon` with `overlap`, at `height`.
pub fn plan_area(
    polygon: &ValidPolygon,
    camera: &SurveyCamera,
    overlap: Overlap,
    height: SurveyHeight,
    angle_deg: f64,
) -> Result<SurveyLines, PlanIssue> {
    let resolved = resolve(&SurveyPattern::Camera {
        camera: camera.clone(),
        overlap,
        height,
    })?;
    plan_resolved(polygon, &resolved, angle_deg)
}

pub(super) fn plan_resolved(
    polygon: &ValidPolygon,
    resolved: &super::Resolved,
    angle_deg: f64,
) -> Result<SurveyLines, PlanIssue> {
    let mut lines = plan_survey(
        polygon,
        resolved.alt_m,
        resolved.line_spacing_m,
        angle_deg,
        resolved.photo_distance_m,
    )?;
    lines.footprint = resolved.footprint;
    Ok(lines)
}

/// `POST /missions/survey/area`: checks the pattern, then the area, then plans.
pub fn plan_area_survey(request: &AreaSurvey) -> Result<PlannedSurvey, PlanIssue> {
    if !request.angle_deg.is_finite() {
        return Err(super::out_of_range(
            "angle_deg",
            request.angle_deg,
            f64::MIN,
            f64::MAX,
        ));
    }
    let resolved = resolve(&request.pattern)?;
    let polygon = area_polygon(&request.area, None)?;
    let lines = plan_resolved(&polygon, &resolved, request.angle_deg)?;
    let basis = basis_of(&request.survey_id, &resolved, &lines);
    let intent = intent_of(&request.area, request.angle_deg, &lines, basis);
    Ok(PlannedSurvey { lines, intent })
}
