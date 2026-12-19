//! Corridor survey (spec MIS-41): passes parallel to a centreline, spread evenly over the corridor
//! width and flown back and forth, as the old `plan_corridor_survey`.
//!
//! A pass is the centreline offset sideways with bevelled outer corners, as GEOS `OffsetCurve`
//! makes it for the old planner (see [`super::offset`]). A pass that falls apart, crosses itself,
//! leaves the corridor, or does not reach both ends of the centreline refuses the corridor with
//! [`PlanIssueCode::CorridorOffsetCollapsed`]: a narrower corridor or a gentler line is needed.
//! Nothing is dropped silently.

use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_geo::tm::to_utmk_in_area;
use simi_geo::{LonLat, Utmk};
use utoipa::ToSchema;

use super::offset::{is_simple, length, offset_curve, stations, within};
use super::{
    LineSegment, MAX_PHOTOS, Resolved, SurveyLines, SurveyPattern, basis_of, issue, photo_points,
    plan_point, positive, resolve, route_length,
};
use crate::plan::{
    AltitudeFrame, CorridorGeometry, CorridorIntent, CorridorPath, PhotoTrigger, PlanAltitude,
    PlanPoint, SurveyCapture,
};
use crate::validate::{MAX_MISSION_ITEMS, PlanIssue, PlanIssueCode, check_corridor_alt};

/// The old planner refused a shorter centreline as a point drawn twice.
const MIN_CENTERLINE_M: f64 = 1.0;

/// How the corridor's altitude is measured: above home, or above the ground under each waypoint,
/// which terrain following ([`crate::terrain_follow::follow`]) turns into heights above home.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CorridorFrame {
    Relative,
    Terrain,
}

impl From<CorridorFrame> for AltitudeFrame {
    fn from(frame: CorridorFrame) -> Self {
        match frame {
            CorridorFrame::Relative => Self::Relative,
            CorridorFrame::Terrain => Self::Terrain,
        }
    }
}

/// A corridor survey request: `POST /missions/survey/corridor`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CorridorSurvey {
    /// Names the survey in the plan's basis.
    pub survey_id: String,
    /// The line as drawn, from its start. Flight starts on the first pass at this end.
    pub centerline: Vec<PlanPoint>,
    /// Across the whole corridor, centred on the line. Passes are `ceil(width / spacing)`.
    pub width_m: f64,
    /// What the pattern's altitude is measured from.
    pub alt_frame: CorridorFrame,
    pub pattern: SurveyPattern,
}

/// A planned corridor and the plan step that flies it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlannedCorridor {
    /// One segment per pass, numbered from the right of the line looking along it.
    pub lines: SurveyLines,
    /// Ready to put in a plan as `MissionIntent::Corridor`.
    pub intent: CorridorIntent,
}

/// `POST /missions/survey/corridor`: checks the pattern and width, then the line, then plans.
pub fn plan_corridor_survey(request: &CorridorSurvey) -> Result<PlannedCorridor, PlanIssue> {
    let resolved = resolve(&request.pattern)?;
    let lines = plan_resolved(
        &request.centerline,
        request.width_m,
        &resolved,
        request.alt_frame,
    )?;
    let geometry = CorridorGeometry {
        centerline: request.centerline.clone(),
        width_m: request.width_m,
        alt: lines.alt,
        line_spacing_m: lines.line_spacing_m,
    };
    let intent = CorridorIntent {
        path: Some(CorridorPath {
            planned_for: geometry.clone(),
            waypoints: lines.waypoints(),
        }),
        geometry,
        capture: SurveyCapture {
            photo: match lines.photo_distance_m {
                Some(m) => PhotoTrigger::Distance { m },
                None => PhotoTrigger::Off,
            },
            video: false,
        },
        basis: basis_of(&request.survey_id, &resolved, &lines),
    };
    Ok(PlannedCorridor { lines, intent })
}

/// The corridor `width_m` wide along `centerline`, flown as `pattern` says at an altitude measured
/// from `frame`. The camera footprint or the spacing decides how many passes cover the width.
pub fn plan_corridor(
    centerline: &[PlanPoint],
    width_m: f64,
    pattern: &SurveyPattern,
    frame: CorridorFrame,
) -> Result<SurveyLines, PlanIssue> {
    plan_resolved(centerline, width_m, &resolve(pattern)?, frame)
}

fn plan_resolved(
    centerline: &[PlanPoint],
    width_m: f64,
    resolved: &Resolved,
    frame: CorridorFrame,
) -> Result<SurveyLines, PlanIssue> {
    let alt = PlanAltitude {
        m: resolved.alt_m,
        frame: frame.into(),
    };
    check_corridor_alt(&alt)?;
    let width_m = positive("width_m", width_m)?;
    let spacing = resolved.line_spacing_m;
    let count = ((width_m / spacing).ceil() as usize).max(1);
    // Bevelled corners add up to two points per vertex. Bounded before any geometry, whose
    // self-intersection check is quadratic in the vertices.
    let estimate = count.saturating_mul(centerline.len()).saturating_mul(2);
    if estimate > MAX_MISSION_ITEMS {
        return Err(too_many_items(estimate));
    }
    let center = centerline_plane(centerline)?;
    // The old planner's backstop: no pass leaves the corridor's buffer.
    let reach_m = width_m / 2.0 + f64::min(1.0, spacing * 0.1);
    let half = (count - 1) as f64 / 2.0;
    let mut passes = Vec::with_capacity(count);
    for k in 0..count {
        let offset = (k as f64 - half) * spacing;
        let mut pass = if offset == 0.0 {
            center.clone()
        } else {
            offset_pass(&center, offset, spacing, reach_m)?
        };
        if k % 2 == 1 {
            pass.reverse();
        }
        passes.push(pass);
    }
    let route: Vec<Utmk> = passes.iter().flatten().copied().collect();
    let items = route.len()
        + if resolved.photo_distance_m.is_some() {
            2
        } else {
            0
        };
    if items > MAX_MISSION_ITEMS {
        return Err(too_many_items(items));
    }
    let photos = match resolved.photo_distance_m {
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
    Ok(SurveyLines {
        alt,
        line_spacing_m: spacing,
        photo_distance_m: resolved.photo_distance_m,
        line_total: count as u32,
        segments: passes
            .iter()
            .enumerate()
            .map(|(k, pass)| LineSegment {
                line: k as u32 + 1,
                points: pass.iter().map(|p| plan_point(*p)).collect(),
            })
            .collect(),
        photos: photos.into_iter().map(plan_point).collect(),
        footprint: resolved.footprint,
    })
}

fn too_many_items(count: usize) -> PlanIssue {
    issue(
        PlanIssueCode::TooManyItems,
        json!({ "count": count, "max": MAX_MISSION_ITEMS }),
    )
}

fn invalid_centerline(reason: &str) -> PlanIssue {
    issue(
        PlanIssueCode::CorridorCenterlineInvalid,
        json!({ "reason": reason }),
    )
}

fn collapsed(reason: &str, offset_m: f64) -> PlanIssue {
    issue(
        PlanIssueCode::CorridorOffsetCollapsed,
        json!({ "reason": reason, "offset_m": offset_m }),
    )
}

/// The centreline on UTM-K, refused unless it has two points or more inside the plane's area, is
/// at least [`MIN_CENTERLINE_M`] long, and does not cross itself.
fn centerline_plane(centerline: &[PlanPoint]) -> Result<Vec<Utmk>, PlanIssue> {
    if centerline.len() < 2 {
        return Err(invalid_centerline("too_few_points"));
    }
    let plane = centerline
        .iter()
        .map(|p| {
            to_utmk_in_area(LonLat {
                lon: p.lon_deg,
                lat: p.lat_deg,
            })
        })
        .collect::<Option<Vec<Utmk>>>()
        .ok_or_else(|| invalid_centerline("out_of_range"))?;
    if length(&plane) < MIN_CENTERLINE_M {
        return Err(invalid_centerline("too_short"));
    }
    if !is_simple(&plane) {
        return Err(invalid_centerline("self_intersecting"));
    }
    Ok(plane)
}

/// One pass `offset_m` to the left of `center` (right when negative), along the centreline, within
/// `reach_m` of it.
fn offset_pass(
    center: &[Utmk],
    offset_m: f64,
    spacing: f64,
    reach_m: f64,
) -> Result<Vec<Utmk>, PlanIssue> {
    // Every offset of a closed line ends where it starts, so it never reaches the far end.
    if center.first() == center.last() {
        return Err(collapsed("partial", offset_m));
    }
    let mut pass = offset_curve(center, offset_m).ok_or_else(|| collapsed("split", offset_m))?;
    if pass.len() < 2 || !is_simple(&pass) {
        return Err(collapsed("self_intersecting", offset_m));
    }
    if !within(center, &pass, reach_m) {
        return Err(collapsed("escape", offset_m));
    }
    // An end level with two parts of the line is read on the part that refuses the pass.
    let eps = 1e-6 * offset_m.abs();
    let mut first = stations(center, pass[0], eps);
    let mut last = stations(center, pass[pass.len() - 1], eps);
    if first.0 > last.0 {
        pass.reverse();
        std::mem::swap(&mut first, &mut last);
    }
    // A line that comes back close to itself can leave a valid pass covering part of it only.
    let reach = spacing.max(2.0);
    if first.1 > reach || last.0 < length(center) - reach {
        return Err(collapsed("partial", offset_m));
    }
    Ok(pass)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use simi_geo::LonLat;
    use simi_mavlink::Firmware;
    use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};

    use super::*;
    use crate::expand::expand;
    use crate::plan::{MissionIntent, MissionItem, MissionPlan, PlanStep, SafetyProfile};
    use crate::terrain::tests::{Behaviour, Fake, tile_bytes};
    use crate::terrain::{Elevation, RETRY_AFTER, Terrain, TerrainConfig, glo30_tile_name};
    use crate::terrain_follow::{FollowConfig, HomeSource, follow, home_ground};

    const PPD: u32 = 120;
    const HEIGHT: f64 = 50.0;
    const LAUNCH: PlanPoint = PlanPoint {
        lat_deg: 37.5,
        lon_deg: 127.44,
    };

    fn spacing(line_spacing_m: f64) -> SurveyPattern {
        SurveyPattern::Spacing {
            alt_m: HEIGHT,
            line_spacing_m,
            photo_distance_m: None,
        }
    }

    fn point(lat_deg: f64, lon_deg: f64) -> PlanPoint {
        PlanPoint { lat_deg, lon_deg }
    }

    fn refusal(centerline: &[PlanPoint], width_m: f64, spacing_m: f64) -> (PlanIssueCode, String) {
        let issue = plan_corridor(
            centerline,
            width_m,
            &spacing(spacing_m),
            CorridorFrame::Relative,
        )
        .expect_err("refused");
        let reason = issue.params["reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        (issue.code, reason)
    }

    #[test]
    fn corridor_rejects_collapsed_offset() {
        // 300 m east, then 300 m back west only 20 m further north: a 120 m corridor's outer
        // passes cannot follow the hairpin.
        let hairpin = [
            point(37.5, 127.0),
            point(37.5, 127.0034),
            point(37.50018, 127.0034),
            point(37.50018, 127.0),
        ];
        let (code, _) = refusal(&hairpin, 120.0, 20.0);
        assert_eq!(code, PlanIssueCode::CorridorOffsetCollapsed);

        // The same line flown as one pass on the centreline is fine.
        let lines = plan_corridor(&hairpin, 10.0, &spacing(20.0), CorridorFrame::Relative)
            .expect("a single pass on the line");
        assert_eq!(lines.line_total, 1);

        let closed = [
            point(37.5, 127.0),
            point(37.5, 127.003),
            point(37.503, 127.003),
            point(37.5, 127.0),
        ];
        assert_eq!(
            refusal(&closed, 40.0, 20.0),
            (PlanIssueCode::CorridorOffsetCollapsed, "partial".into())
        );

        for (line, reason) in [
            (vec![point(37.5, 127.0)], "too_few_points"),
            (
                vec![point(37.5, 127.0), point(37.5, 127.000_005)],
                "too_short",
            ),
            (
                vec![point(37.5, 100.0), point(37.5, 100.01)],
                "out_of_range",
            ),
            (
                vec![
                    point(37.5, 127.0),
                    point(37.502, 127.002),
                    point(37.502, 127.0),
                    point(37.5, 127.002),
                ],
                "self_intersecting",
            ),
        ] {
            assert_eq!(
                refusal(&line, 40.0, 20.0),
                (PlanIssueCode::CorridorCenterlineInvalid, reason.into()),
                "{reason}"
            );
        }
    }

    #[test]
    fn corridor_refuses_a_pass_that_ends_level_with_two_parts_of_the_line() {
        // The line folds back near itself. One pass ends exactly as far from the line's start as
        // from a later leg; the old planner read that end on the later leg and refused.
        let folded = [
            point(37.510856040982254, 127.15627473517743),
            point(37.51082934319165, 127.15622598086952),
            point(37.51102777938098, 127.1573300018704),
            point(37.51137831626838, 127.15666805458626),
            point(37.511024811271355, 127.15676627711319),
            point(37.51097318941347, 127.15678445132927),
        ];
        assert_eq!(
            refusal(&folded, 115.1033934941409, 57.55169674707045),
            (PlanIssueCode::CorridorOffsetCollapsed, "partial".into())
        );
    }

    #[test]
    fn corridor_refuses_a_huge_line_before_any_geometry() {
        let line: Vec<PlanPoint> = (0..40_000)
            .map(|i| point(37.5 + f64::from(i) * 1e-5, 127.0 + f64::from(i % 2) * 1e-5))
            .collect();
        let started = std::time::Instant::now();
        let issue = plan_corridor(&line, 10.0, &spacing(20.0), CorridorFrame::Relative)
            .expect_err("refused");
        assert_eq!(issue.code, PlanIssueCode::TooManyItems);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn corridor_has_no_altitude_cap() {
        let line = [point(37.5, 127.0), point(37.5, 127.01)];
        let pattern = SurveyPattern::Spacing {
            alt_m: 2_000.0,
            line_spacing_m: 20.0,
            photo_distance_m: None,
        };
        let lines = plan_corridor(&line, 40.0, &pattern, CorridorFrame::Terrain).unwrap();
        assert_eq!(
            lines.alt,
            PlanAltitude {
                m: 2_000.0,
                frame: AltitudeFrame::Terrain
            }
        );

        // The 1 m floor validation holds is the planner's too: no plan it would then refuse.
        let low = SurveyPattern::Spacing {
            alt_m: 0.5,
            line_spacing_m: 20.0,
            photo_distance_m: None,
        };
        let issue = plan_corridor(&line, 40.0, &low, CorridorFrame::Relative).expect_err("floor");
        assert_eq!(issue.code, PlanIssueCode::ValueOutOfRange);
        assert_eq!(issue.params["field"], "alt");
    }

    /// 100 m ground with a 400 m north-south ridge along 127.5E, about 2 km wide, and no data
    /// east of 127.6E.
    fn ridge(p: LonLat) -> f32 {
        if p.lon > 127.6 {
            return -32768.0;
        }
        (100.0 + 400.0 * (-((p.lon - 127.5) / 0.02).powi(2)).exp()) as f32
    }

    fn terrain(dir: &std::path::Path) -> Terrain {
        let path = dir.join(format!("{}.tif", glo30_tile_name(37, 127)));
        std::fs::write(path, tile_bytes(37, 127, PPD, ridge)).unwrap();
        Terrain::new(
            TerrainConfig {
                dir: dir.to_owned(),
                posts_per_degree: PPD,
                memory_budget_bytes: 1 << 20,
                online_wait: Duration::from_millis(300),
                retry_after: RETRY_AFTER,
            },
            Fake::new(false, Behaviour::Fail),
        )
    }

    /// A plan that takes off and flies the corridor along `centerline` above the ground.
    fn corridor_plan(centerline: Vec<PlanPoint>) -> MissionPlan {
        let planned = plan_corridor_survey(&CorridorSurvey {
            survey_id: "c1".into(),
            centerline,
            width_m: 100.0,
            alt_frame: CorridorFrame::Terrain,
            pattern: spacing(50.0),
        })
        .expect("planned");
        let step = |id: &str, item| PlanStep {
            id: id.into(),
            item,
        };
        MissionPlan {
            version: crate::plan::PlanVersion,
            name: "corridor".into(),
            head: vec![
                step(
                    "takeoff",
                    MissionItem::Takeoff {
                        alt: PlanAltitude {
                            m: HEIGHT,
                            frame: AltitudeFrame::Terrain,
                        },
                    },
                ),
                step(
                    "corridor",
                    MissionItem::Intent {
                        intent: MissionIntent::Corridor(Box::new(planned.intent)),
                    },
                ),
            ],
            lanes: Vec::new(),
            tail: vec![step("end", MissionItem::Rtl)],
            fences: Vec::new(),
            safety: SafetyProfile::default(),
        }
    }

    #[test]
    fn corridor_path_planned_for_other_geometry_is_stale() {
        let mut plan = corridor_plan(vec![point(37.5, 127.46), point(37.5, 127.54)]);
        let checks = crate::validate::Checks {
            firmware: Some(Firmware::Px4),
            launch: Some(LAUNCH),
            fences: None,
        };
        let codes = |plan: &MissionPlan| -> Vec<PlanIssueCode> {
            crate::validate::validate(plan, &checks)
                .iter()
                .map(|issue| issue.code)
                .collect()
        };
        assert_eq!(codes(&plan), Vec::<PlanIssueCode>::new());
        let MissionItem::Intent {
            intent: MissionIntent::Corridor(corridor),
        } = &mut plan.head[1].item
        else {
            panic!("the corridor step");
        };
        corridor.geometry.width_m = 200.0;
        assert_eq!(codes(&plan), [PlanIssueCode::SurveyNotPlanned]);
    }

    #[tokio::test]
    async fn corridor_terrain_follow() {
        let dir = tempfile::tempdir().unwrap();
        let terrain = terrain(dir.path());
        let home = home_ground(&terrain, LAUNCH, 0.0, HomeSource::PlannedTakeoff)
            .await
            .unwrap();

        // Across the ridge: every stretch keeps its clearance above the highest ground under it.
        let plan = corridor_plan(vec![point(37.5, 127.46), point(37.5, 127.54)]);
        let items = expand(&plan, Firmware::ArduPilot, None, LAUNCH)
            .expect("the plan checks")
            .items;
        assert!(
            items
                .iter()
                .any(|e| e.item.frame == MavFrame::MAV_FRAME_GLOBAL_TERRAIN_ALT)
        );
        let followed = follow(&items, &home, &terrain, &FollowConfig::default())
            .await
            .expect("known ground");
        assert!(!followed.added.is_empty(), "the ridge needs added points");
        let flown: Vec<(LonLat, f64)> = followed
            .items
            .iter()
            .filter(|e| e.item.command == MavCmd::MAV_CMD_NAV_WAYPOINT)
            .map(|e| {
                assert_eq!(e.item.frame, MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT);
                (
                    LonLat {
                        lon: f64::from(e.item.y) / 1e7,
                        lat: f64::from(e.item.x) / 1e7,
                    },
                    home.amsl_m() + f64::from(e.item.z),
                )
            })
            .collect();
        let points: Vec<LonLat> = flown.iter().map(|(p, _)| *p).collect();
        let profile = terrain.path(&points, 30.0).await.unwrap();
        let keep = HEIGHT * (1.0 - FollowConfig::default().clearance_ratio);
        for (n, leg) in profile.legs.iter().enumerate() {
            // A climb or descent in place.
            if points[n] == points[n + 1] {
                continue;
            }
            let Elevation::Known {
                amsl_m: ceiling, ..
            } = leg.ceiling
            else {
                panic!("leg {n} ceiling unknown");
            };
            let low = flown[n].1.min(flown[n + 1].1);
            assert!(
                low >= ceiling + keep - 0.01,
                "leg {n} at {low} m over a {ceiling} m ceiling"
            );
        }

        // Into ground with no data: refused, never flown as if the ground were 0 m.
        let plan = corridor_plan(vec![point(37.5, 127.56), point(37.5, 127.64)]);
        let items = expand(&plan, Firmware::ArduPilot, None, LAUNCH)
            .expect("the plan checks")
            .items;
        let issues = follow(&items, &home, &terrain, &FollowConfig::default())
            .await
            .expect_err("unknown ground refuses");
        assert!(
            issues
                .iter()
                .any(|issue| issue.code == PlanIssueCode::TerrainUnknown),
            "{issues:?}"
        );
    }
}
