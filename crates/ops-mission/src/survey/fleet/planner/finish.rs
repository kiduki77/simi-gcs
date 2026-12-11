//! What a run ends with: the facts of a refusal, or the finished plan with its checks.

use super::*;

pub(super) fn no_plan_facts(
    counts: [usize; 4],
    vehicles: usize,
    checked: usize,
    boundary: bool,
    detail: Map<String, Value>,
) -> Value {
    let mut facts = Map::new();
    facts.insert("vehicles".into(), json!(vehicles));
    facts.insert("checked".into(), json!(checked));
    facts.insert("splits".into(), json!(counts.iter().sum::<usize>()));
    for (stage, count) in STAGES.iter().zip(counts) {
        facts.insert(format!("splits_{stage}"), json!(count));
    }
    facts.insert("boundary_ordered".into(), json!(boundary));
    facts.extend(detail);
    Value::Object(facts)
}

pub(super) fn separation_detail(
    ctx: &Ctx<'_>,
    misses: &[Vec<Choice>],
    cost: &ZoneCost<'_>,
) -> Map<String, Value> {
    separation_detail_with(ctx, misses, cost, ctx.c.boundary)
}

/// The clash that comes closest to clearing, among the first candidates blocked in space.
pub(super) fn separation_detail_with(
    ctx: &Ctx<'_>,
    misses: &[Vec<Choice>],
    cost: &ZoneCost<'_>,
    boundary: bool,
) -> Map<String, Value> {
    let c = ctx.c;
    let mut detail = Map::new();
    if misses.iter().all(Vec::is_empty) {
        detail.insert("reason".into(), json!("items"));
        return detail;
    }
    let mut nearest: Option<NearMiss> = None;
    for choice in misses.iter().take(NEAR_MISS_CANDIDATES).flatten() {
        let profiles: Vec<Vec<Xyz>> = (0..ctx.n()).map(|d| ctx.profile(choice, d, cost)).collect();
        let found = near_miss(
            &profiles,
            &choice.layers,
            &c.homes,
            ctx.alt(),
            c.h_min,
            c.v_min,
            boundary,
            nearest.as_ref(),
        );
        if let Some(found) = found
            && found.better_than(nearest.as_ref())
        {
            nearest = Some(found);
        }
    }
    detail.insert("reason".into(), json!("separation"));
    if let Some(nearest) = nearest {
        detail.extend(clash_facts(
            &nearest.worst,
            &c.names,
            &c.frame,
            c.h_min,
            c.v_min,
        ));
    }
    detail
}

pub(super) fn coverage_shortfall(cover: &PhotoCoverage, frame: &Frame) -> Map<String, Value> {
    let unseen = cover.seen_once < MIN_SEEN_ONCE;
    let at = if unseen {
        cover.unseen_at
    } else {
        cover.thin_at
    };
    let mut facts = Map::new();
    facts.insert(
        "reason".into(),
        json!(if unseen {
            "coverage_gap"
        } else {
            "coverage_thin"
        }),
    );
    facts.insert(
        "covered_pct".into(),
        json!(py_round(
            (if unseen {
                cover.seen_once
            } else {
                cover.multi_view
            }) * 100.0,
            1
        )),
    );
    facts.insert(
        "needed_pct".into(),
        json!(py_round(
            (if unseen {
                MIN_SEEN_ONCE
            } else {
                MIN_MULTI_VIEW
            }) * 100.0,
            1
        )),
    );
    if let Some(at) = at {
        let ll = frame.lonlat(at);
        facts.insert("short_lon".into(), json!(ll.lon));
        facts.insert("short_lat".into(), json!(ll.lat));
    }
    facts
}

/// GEOS `Point.buffer(50)`: 64 chords, the first vertex due east.
pub(super) fn home_disc(home: Xy) -> Poly {
    let inc = 2.0 * std::f64::consts::PI / 64.0;
    Poly::simple(
        (0..64)
            .map(|i| {
                let angle = -f64::from(i) * inc;
                xy(
                    home.x + HOME_ZONE_M * angle.cos(),
                    home.y + HOME_ZONE_M * angle.sin(),
                )
            })
            .collect(),
    )
}

/// The least horizontal gap between two vehicles' home-to-home paths, outside the homes' discs.
pub(super) fn horizontal_margin(routes: &[Vec<Xy>], homes: &[Xy]) -> f64 {
    if routes.len() < 2 {
        return f64::INFINITY;
    }
    let discs: Vec<Poly> = homes.iter().map(|&h| home_disc(h)).collect();
    let paths: Vec<Vec<Vec<Xy>>> = routes
        .iter()
        .enumerate()
        .map(|(d, r)| {
            let mut path = vec![homes[d]];
            path.extend_from_slice(r);
            path.push(homes[d]);
            outside_discs(&path, &discs)
        })
        .collect();
    let mut best = f64::INFINITY;
    for a in 0..paths.len() {
        for b in a + 1..paths.len() {
            best = best.min(lines_distance(&paths[a], &paths[b]));
        }
    }
    best
}

/// The stretches of a path outside every disc. Distance does not depend on how they join.
pub(super) fn outside_discs(path: &[Xy], discs: &[Poly]) -> Vec<Vec<Xy>> {
    let mut pieces: Vec<Vec<Xy>> = Vec::new();
    for w in path.windows(2) {
        let (a, b) = (w[0], w[1]);
        let inside = discs.iter().fold(simi_geo::Spans::empty(), |all, d| {
            all.union(&d.inside_spans(a, b))
        });
        let at = |t: f64| xy(a.x + t * (b.x - a.x), a.y + t * (b.y - a.y));
        for &(t0, t1) in inside.complement().intervals() {
            if t1 > t0 {
                pieces.push(vec![at(t0), at(t1)]);
            }
        }
    }
    pieces
}

pub(super) fn nearest(points: &[Xy], target: Xy) -> Xy {
    let mut best = points[0];
    for &p in &points[1..] {
        if dist(p, target) < dist(best, target) {
            best = p;
        }
    }
    best
}

pub(super) fn input_hash(
    c: &CheckedRequest,
    terrain: Result<&SurveyTerrain, FleetTerrainGap>,
) -> String {
    let mut hash = Sha256::new();
    hash.update(ENGINE_VERSION.as_bytes());
    hash.update(serde_json::to_vec(&c.request).expect("the request serializes"));
    match terrain {
        Ok(t) => hash.update(t.fingerprint().as_bytes()),
        Err(gap) => hash.update(format!("{gap:?}").as_bytes()),
    }
    hex::encode(hash.finalize())
}

/// Each home's ground above the first home's, and the lowest clearance, or why the ground fails.
pub(super) fn terrain_judgement(
    ctx: &Ctx<'_>,
    terrain: &SurveyTerrain,
    profiles: &[Vec<Xyz>],
) -> Result<(Vec<f64>, f64), FleetRejection> {
    let c = ctx.c;
    // Engine altitudes are above the first home's ground, so layers stay a vertical minimum apart
    // whatever each home's height.
    let grounds: Option<Vec<f64>> = c
        .request
        .vehicles
        .iter()
        .map(|v| {
            terrain.ground(simi_geo::LonLat {
                lon: v.home.lon_deg,
                lat: v.home.lat_deg,
            })
        })
        .collect();
    let Some(grounds) = grounds else {
        return Err(reject(
            FleetRejectionCode::SurveyTerrainIncomplete,
            json!({}),
        ));
    };
    let reference = grounds[0];
    let offsets: Vec<f64> = grounds.iter().map(|g| g - reference).collect();
    let mut lowest: Option<f64> = None;
    for (d, path) in profiles.iter().enumerate() {
        let Some(found) = path_clearance(terrain, path, reference, &c.frame) else {
            return Err(reject(
                FleetRejectionCode::SurveyTerrainIncomplete,
                json!({}),
            ));
        };
        if found.clearance_m < MIN_TERRAIN_CLEARANCE_M {
            return Err(reject(
                FleetRejectionCode::SurveyTerrainClearance,
                json!({
                    "vehicle": c.names[d],
                    "clearance_m": py_round(found.clearance_m, 1),
                    "needed_m": MIN_TERRAIN_CLEARANCE_M,
                }),
            ));
        }
        let top = path.iter().map(|q| q.z).fold(f64::NEG_INFINITY, f64::max) - offsets[d];
        if top > c.request.max_alt_m + 1e-6 {
            return Err(reject(
                FleetRejectionCode::SurveyTerrainCeiling,
                json!({
                    "vehicle": c.names[d],
                    "top_m": py_round(top, 1),
                    "max_m": c.request.max_alt_m,
                }),
            ));
        }
        lowest = Some(lowest.map_or(found.clearance_m, |l: f64| l.min(found.clearance_m)));
    }
    Ok((offsets, lowest.unwrap_or(f64::INFINITY)))
}

pub(super) fn length_of(route: &[Xy]) -> f64 {
    route
        .windows(2)
        .map(|w| {
            let (dx, dy) = (w[1].x - w[0].x, w[1].y - w[0].y);
            (dx * dx + dy * dy).sqrt()
        })
        .sum()
}

/// Survey route length more than 1 m outside the area.
pub(super) fn outside_area(route: &[Xy], area: &Poly) -> f64 {
    route
        .windows(2)
        .map(|w| {
            let (a, b) = (w[0], w[1]);
            let covered = area.inside_spans(a, b).union(&area.near_spans(a, b, 1.0));
            let outside: f64 = covered
                .complement()
                .intervals()
                .iter()
                .map(|&(t0, t1)| t1 - t0)
                .sum();
            outside * dist(a, b)
        })
        .sum()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish(
    ctx: &Ctx<'_>,
    cost: &ZoneCost<'_>,
    choice: &Choice,
    approaches: &[Approach],
    timings: &[BoundaryTiming],
    cover: &PhotoCoverage,
    line_info: &[(usize, usize, usize, Xy)],
    sweep_deg: f64,
    line_count: usize,
    fastest_s: f64,
    candidates_considered: usize,
    terrain: Result<&SurveyTerrain, FleetTerrainGap>,
) -> Result<FleetSurveyPlan, FleetRejection> {
    let c = ctx.c;
    let n = ctx.n();
    let dyn_ = c.dynamics;
    let profiles: Vec<Vec<Xyz>> = (0..n).map(|d| ctx.profile(choice, d, cost)).collect();
    let times: Vec<f64> = profiles.iter().map(|p| profile_time(&dyn_, p)).collect();
    let exposures: Vec<f64> = profiles
        .iter()
        .map(|p| {
            ctx.zones
                .exposure(&p.iter().map(|q| q.p).collect::<Vec<_>>())
        })
        .collect();
    let longest = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if let Some(minutes) = c.request.battery_minutes {
        let over: Vec<&str> = (0..n)
            .filter(|&d| times[d] > minutes * 60.0)
            .map(|d| c.names[d].as_str())
            .collect();
        if !over.is_empty() {
            return Err(reject(
                FleetRejectionCode::SurveyBatteryExceeded,
                json!({
                    "vehicles": over.join(", "),
                    "longest_min": py_round(longest / 60.0, 1),
                    "limit_min": minutes,
                }),
            ));
        }
    }
    let (offsets, terrain_check) = match terrain {
        Ok(t) => {
            let (offsets, lowest) = terrain_judgement(ctx, t, &profiles)?;
            (
                offsets,
                FleetTerrainCheck::Checked {
                    source: t.source.clone(),
                    surface_kind: t.surface_kind.clone(),
                    min_clearance_m: py_round(lowest, 1),
                },
            )
        }
        Err(reason) => (vec![0.0; n], FleetTerrainCheck::NotChecked { reason }),
    };
    let hash = input_hash(c, terrain);
    let trigger = py_round(c.inputs.trigger_distance_m, 2);
    let vehicles: Vec<FleetVehiclePlan> = (0..n)
        .map(|d| {
            let (first_line, last_line, cells, rally) = line_info[d];
            let route = &choice.routes[d];
            FleetVehiclePlan {
                index: d,
                name: c.names[d].clone(),
                first_line,
                last_line,
                cells,
                layer_m: py_round(choice.layers[d] - offsets[d], 2),
                slope_in: choice.slopes[d].slope_in,
                slope_out: choice.slopes[d].slope_out,
                survey_route: route
                    .iter()
                    .map(|&p| plan_point(c.frame.lonlat(p)))
                    .collect(),
                flight_path: profiles[d]
                    .iter()
                    .map(|q| {
                        let ll = c.frame.lonlat(q.p);
                        FleetFlightPoint {
                            lat_deg: ll.lat,
                            lon_deg: ll.lon,
                            alt_m: py_round(q.z - offsets[d], 2),
                        }
                    })
                    .collect(),
                flight_s: py_round(times[d], 1),
                survey_length_m: py_round(length_of(route), 1),
                soft_zone_m: py_round(exposures[d], 1),
                rally: plan_point(c.frame.lonlat(rally)),
                home_offset_m: py_round(offsets[d], 2),
                basis: basis(c, &hash, trigger, first_line, last_line, line_count),
            }
        })
        .collect();
    let outside: f64 = choice.routes.iter().map(|r| outside_area(r, &c.area)).sum();
    let layers = &choice.layers;
    Ok(FleetSurveyPlan {
        engine_version: ENGINE_VERSION.to_owned(),
        input_hash: hash,
        sweep_deg,
        alt_m: py_round(c.inputs.altitude_m, 2),
        line_spacing_m: py_round(c.inputs.line_spacing_m, 2),
        trigger_distance_m: trigger,
        gsd_m_per_px: c.inputs.achieved_gsd_m_per_px,
        line_count,
        makespan_s: py_round(longest, 1),
        fastest_feasible_s: py_round(fastest_s, 1),
        launch_order: launch_order(layers),
        landing_order: landing_order(layers),
        candidates_considered,
        time_separated_boundary: !timings.is_empty(),
        launch_spread_s: c.time_margin.launch_spread_s,
        cruise_speed_ms: dyn_.cruise_speed_ms,
        terrain: terrain_check,
        vehicles,
        checks: FleetChecks {
            approaches: approaches
                .iter()
                .map(|a| FleetApproach {
                    a: c.names[a.a].clone(),
                    b: c.names[a.b].clone(),
                    horizontal_m: py_round(a.horizontal_m, 1),
                    vertical_m: py_round(a.vertical_m, 1),
                    at: plan_point(a.at),
                    conflict: a.conflict,
                })
                .collect(),
            boundary_timings: timings
                .iter()
                .map(|t| FleetBoundaryTiming {
                    first: t.first,
                    second: t.second,
                    worst_gap_s: py_round(t.worst_gap_s, 0) as i64,
                    ok: t.ok,
                })
                .collect(),
            coverage: FleetCoverage {
                seen_once_pct: py_round(cover.seen_once * 100.0, 2),
                multi_view_pct: py_round(cover.multi_view * 100.0, 2),
                photos: cover.photos,
            },
            outside_area_m: py_round(outside, 1),
            soft_zone_m: py_round(exposures.iter().fold(0.0, |a, b| a + b), 1),
            horizontal_margin_m: (n >= 2)
                .then(|| py_round(horizontal_margin(&choice.routes, &c.homes), 1)),
        },
    })
}

/// A search or an expanding square has no target to match; a 3D second grid carries only the
/// first grid's line numbers.
pub(super) fn basis(
    c: &CheckedRequest,
    survey_id: &str,
    trigger: f64,
    first_line: usize,
    last_line: usize,
    line_count: usize,
) -> Option<SurveyBasis> {
    let r = &c.request;
    if r.purpose == FleetPurpose::Search || r.pattern != FleetPattern::Parallel {
        return None;
    }
    Some(SurveyBasis {
        survey_id: survey_id.to_owned(),
        target_gsd_m_per_px: r.target_gsd_m_per_px,
        front_overlap: r.overlap.front,
        side_overlap: r.overlap.side,
        gimbal_pitch_deg: r.gimbal_pitch_deg,
        trigger_distance_m: trigger,
        line_first: first_line as u32,
        line_last: last_line as u32,
        line_total: line_count as u32,
        georeferencing: Georeferencing::Gcp,
        camera: Some(r.camera.clone()),
    })
}
