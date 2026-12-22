//! World capture profile combinations (spec MIS-47): one site plan out of any of the six profiles,
//! nadir, cross grid, five-direction oblique, building rings, terrain following and quality
//! guided revisit. Terrain following is not a profile of its own: the intent's [`AltitudeMode`]
//! applies to every profile.
//!
//! **Order.** Profiles fly nadir, cross grid, oblique, rings, revisit, whatever order the intent
//! lists them in. Profiles of one kind keep their listed order.
//!
//! **One photo per place.** Two photos are the same when they are within [`SAME_PLACE_M`] of each
//! other and their gimbal pitch and heading each within [`SAME_ANGLE_DEG`]. A pass whose every
//! photo an earlier pass already takes is not flown; the five-direction profile's nadir grid is
//! not flown after a nadir grid at the same angle. A pass that only shares some photos still
//! flies, because the camera fires along the line, but the report counts each place once.
//!
//! **Sorties.** With a battery the passes are split into sorties, each flown from home and back
//! within the battery above its reserve and within the mission item limit. A grid splits between
//! lines. Building rings and facades split only where a building's capture starts at its transit
//! height, never between its rings. The flight time follows the fleet survey's model
//! ([`super::fleet::dynamics`]).
//!
//! **Altitude.** No profile has a ceiling of its own. Each flies the altitude its GSD target
//! needs, and a profile above the altitude limit (spec C-9, G4-36) gets `above_altitude_limit`,
//! which upload passes with an approval number. The plan judges the waypoints above the ground
//! under them; upload judges the whole path.

use std::collections::HashMap;
use std::ops::{Range, RangeInclusive};

use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_geo::{Utmk, to_utmk};
use utoipa::ToSchema;

use super::capture_manifest::{CaptureManifest, intent_digest};
use super::capture_quality::{self, CaptureQuality, Photo, QualityGrid};
use super::fleet::dynamics::{FlightDynamics, Xyz, profile_time};
use super::structure::{self, StructurePlan};
use super::world_capture::{
    AltitudeMode, CaptureLine, CapturePass, CapturePath, CaptureProfile, CaptureTrigger,
    CaptureWorld, PassPhoto, PassPlan, PassView, PlannedWorldCapture, WorldCaptureRequest,
    WorldCaptureStep, check_intent, grid_passes, grounds, lonlat, pass_photos,
};
use super::{MAX_PHOTOS, issue, out_of_range, plan_point};
use crate::expand::pass_item_count;
use crate::http::blocking;
use crate::plan::{AltitudeFrame, BatteryReserve, PhotoTrigger, PlanAltitude};
use crate::validate::{MAX_MISSION_ITEMS, PlanIssue, PlanIssueCode};

/// Photos this close, and as close in gimbal angle, are one photo.
pub const SAME_PLACE_M: f64 = 1.0;
pub const SAME_ANGLE_DEG: f64 = 5.0;
const FLIGHT_TIME_S: RangeInclusive<f64> = 60.0..=7200.0;
const CRUISE_SPEED_MPS: RangeInclusive<f64> = 1.0..=20.0;
const RESERVE_PERCENT: RangeInclusive<f64> = 5.0..=50.0;
/// Takeoff and return to launch around every sortie.
const SORTIE_ITEMS: usize = 2;

/// A capture profile, by kind, in flight order.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ProfileTag {
    Nadir,
    CrossGrid,
    FiveDirOblique,
    BuildingOrbit,
    QualityGuidedRevisit,
}

impl ProfileTag {
    pub fn of(profile: &CaptureProfile) -> ProfileTag {
        match profile {
            CaptureProfile::Nadir(_) => ProfileTag::Nadir,
            CaptureProfile::CrossGrid(_) => ProfileTag::CrossGrid,
            CaptureProfile::FiveDirOblique { .. } => ProfileTag::FiveDirOblique,
            CaptureProfile::BuildingOrbit(_) => ProfileTag::BuildingOrbit,
            CaptureProfile::QualityGuidedRevisit { .. } => ProfileTag::QualityGuidedRevisit,
        }
    }
}

/// The battery a capture is split for. The flight time is the vehicle's on a full battery at
/// cruise, the reserve the mission safety profile's (G4-22).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureBattery {
    /// 60 to 7200 s.
    pub flight_time_s: f64,
    /// 1 to 20 m/s, the speed every leg without a time trigger flies.
    pub cruise_speed_mps: f64,
    pub reserve: BatteryReserve,
}

/// The passes of one profile, consecutive in the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureSegment {
    pub profile: ProfileTag,
    pub first_pass: u32,
    /// 0 when every pass of the profile was already flown by an earlier one.
    pub passes: u32,
    /// The profile's photos an earlier pass already takes.
    pub merged_photos: u32,
}

/// One flight of a capture: consecutive passes of the path.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SortieSplit {
    pub first_pass: u32,
    pub passes: u32,
    /// The mission items it expands to, takeoff and return included.
    pub items: u32,
    /// Takeoff to landing at home, by the flight model. `null` without a battery.
    pub estimated_s: Option<f64>,
}

/// One pass as composed: its profile, the plan it flies, and its photos.
struct Flown {
    profile: ProfileTag,
    pass: CapturePass,
    photos: Vec<Photo>,
    /// For a grid pass, its front and side overlap as planned.
    overlap: Option<(f64, f64)>,
    /// For a building pass, its index in the structure plan.
    structure: Option<usize>,
    /// Each line's ends, height above home's ground and above the ground under them.
    ends: Vec<[End; 2]>,
}

#[derive(Debug, Clone, Copy)]
struct End {
    over_home_m: f64,
    agl_m: f64,
}

/// Plans a world capture from its profiles together.
pub async fn compose(
    world: &CaptureWorld,
    request: WorldCaptureRequest,
) -> Result<PlannedWorldCapture, PlanIssue> {
    let intent = request.intent;
    let polygon = check_intent(&intent)?;
    if let Some(battery) = intent.battery {
        check_battery(battery)?;
    }
    if intent.profiles.is_empty() {
        return Err(issue(
            PlanIssueCode::CaptureProfilesUnsupported,
            json!({ "count": 0 }),
        ));
    }
    if let Some(request) = intent.profiles.iter().find_map(|p| match p {
        CaptureProfile::QualityGuidedRevisit { request } => Some(request),
        _ => None,
    }) {
        return Err(issue(
            PlanIssueCode::ReshootNotApproved,
            json!({ "request": request }),
        ));
    }
    let mut ordered: Vec<&CaptureProfile> = intent.profiles.iter().collect();
    ordered.sort_by_key(|p| ProfileTag::of(p));
    let mut tags: Vec<ProfileTag> = ordered.iter().map(|p| ProfileTag::of(p)).collect();
    tags.dedup();

    let grids: Vec<(ProfileTag, Vec<PassPlan>)> = {
        let intent = intent.clone();
        let polygon = polygon.clone();
        let profiles: Vec<CaptureProfile> = ordered.iter().map(|p| (*p).clone()).collect();
        blocking(move || {
            profiles
                .iter()
                .map(|p| Ok((ProfileTag::of(p), grid_passes(&intent, &polygon, p)?)))
                .filter(|planned| !matches!(planned, Ok((_, passes)) if passes.is_empty()))
                .collect::<Result<_, PlanIssue>>()
        })
        .await?
    };
    let captures = structure::structures(ordered.iter().copied());
    let structure = match captures.is_empty() {
        true => None,
        false => Some(
            structure::plan_structures(
                &world.terrain,
                world.buildings.as_ref(),
                &intent,
                &captures,
            )
            .await?,
        ),
    };

    let frame = match intent.altitude {
        AltitudeMode::Fixed => AltitudeFrame::Relative,
        AltitudeMode::TerrainFollow(_) => AltitudeFrame::Terrain,
    };
    let mut flown = Vec::new();
    for (profile, passes) in &grids {
        for pass in passes {
            let photos = pass_photos(pass);
            flown.push(Flown {
                profile: *profile,
                pass: grid_pass(pass, frame, intent.trigger),
                overlap: Some(capture_quality::pass_overlap(pass, &photos)),
                photos: photos
                    .iter()
                    .map(|photo| grid_photo(photo, *profile))
                    .collect(),
                structure: None,
                ends: Vec::new(),
            });
        }
    }
    let (judge, structure_passes) = match structure {
        Some(StructurePlan {
            passes,
            photos,
            judge,
        }) => {
            let count = passes.len();
            for (n, (pass, photos)) in passes.into_iter().zip(photos).enumerate() {
                flown.push(Flown {
                    profile: ProfileTag::BuildingOrbit,
                    pass,
                    photos,
                    overlap: None,
                    structure: Some(n),
                    ends: Vec::new(),
                });
            }
            (Some(judge), count)
        }
        None => (None, 0),
    };
    let taken: usize = flown.iter().map(|f| f.photos.len()).sum();
    if taken > MAX_PHOTOS {
        return Err(issue(
            PlanIssueCode::SurveyTooManyPhotos,
            json!({ "count": taken, "max": MAX_PHOTOS }),
        ));
    }

    let home = request.home.map_or_else(
        || {
            flown
                .first()
                .and_then(|f| f.pass.lines.first())
                .map_or(polygon.plane()[0], |line| utmk(line.from))
        },
        utmk,
    );
    let grid_profiles = !grids.is_empty();
    let quality_grid = grid_profiles.then(|| QualityGrid::over(&polygon));
    let mut needed: Vec<Utmk> = quality_grid.iter().flat_map(QualityGrid::points).collect();
    let samples = needed.len();
    needed.push(home);
    let follows = matches!(intent.altitude, AltitudeMode::TerrainFollow(_));
    for f in &flown {
        if follows && f.overlap.is_some() {
            needed.extend(f.photos.iter().map(|photo| photo.at));
        }
        needed.extend(
            f.pass
                .lines
                .iter()
                .flat_map(|line| [utmk(line.from), utmk(line.to)]),
        );
    }
    let heights = grounds(&world.terrain, needed).await?;
    let (sample_heights, rest) = heights.split_at(samples);
    let home_ground = rest[0];
    let mut rest = &rest[1..];
    for f in &mut flown {
        if f.overlap.is_some() {
            let photo_grounds;
            (photo_grounds, rest) = match follows {
                true => rest.split_at(f.photos.len()),
                false => (&[][..], rest),
            };
            for (n, photo) in f.photos.iter_mut().enumerate() {
                let ground = photo_grounds.get(n).copied().unwrap_or(home_ground);
                photo.amsl_m = ground + f.pass.alt.m;
            }
        }
        let wp;
        (wp, rest) = rest.split_at(f.pass.lines.len() * 2);
        f.ends = wp
            .chunks(2)
            .map(|pair| [pair[0], pair[1]].map(|ground| end(f.pass.alt, ground, home_ground)))
            .collect();
    }

    let mut merged: HashMap<ProfileTag, u32> = HashMap::new();
    let mut places = Places::default();
    let mut kept: Vec<Flown> = Vec::with_capacity(flown.len());
    let mut unique: Vec<Photo> = Vec::with_capacity(taken);
    let mut structure_own: Vec<Vec<Photo>> = vec![Vec::new(); structure_passes];
    for f in flown {
        let same: Vec<bool> = f.photos.iter().map(|p| places.has(p)).collect();
        let count = same.iter().filter(|s| **s).count();
        *merged.entry(f.profile).or_default() += u32::try_from(count).unwrap_or(u32::MAX);
        if !f.photos.is_empty() && count == f.photos.len() {
            continue;
        }
        let new: Vec<Photo> = f
            .photos
            .iter()
            .zip(&same)
            .filter(|(_, same)| !**same)
            .map(|(photo, _)| *photo)
            .collect();
        for photo in &new {
            places.add(photo);
        }
        match f.structure {
            Some(n) => structure_own[n] = new,
            None => unique.extend(new),
        }
        kept.push(f);
    }

    let quality = {
        let camera = intent.camera.clone();
        let targets = intent.targets;
        let tags = tags.clone();
        let grid = quality_grid.map(|grid| grid.with_ground(sample_heights.to_vec()));
        let overlaps: Vec<(f64, f64)> = kept.iter().filter_map(|f| f.overlap).collect();
        let taken: Vec<Photo> = kept.iter().flat_map(|f| f.photos.iter().copied()).collect();
        blocking(move || {
            let mut all = unique.clone();
            all.extend(structure_own.iter().flatten());
            let ground = grid.map(|grid| {
                capture_quality::assess(&grid, &all, &camera, &targets, &overlaps, &tags)
            });
            let walls = judge.map(|judge| judge.assess(&structure_own, &unique, &tags));
            union(ground, walls, taken.len())
        })
        .await
    };

    let issues = altitude_issues(world, &kept).await;
    let sorties = split(&kept, home, intent.battery)?;
    let photos = kept
        .iter()
        .flat_map(|f| f.photos.iter().map(|photo| plan_point(photo.at)))
        .collect();
    let (passes, segments, sorties) = rebuild(&kept, &sorties, &tags, &merged);
    let manifest = CaptureManifest {
        intent_digest: intent_digest(&intent),
        camera: intent.camera.clone(),
        trigger: intent.trigger,
        exposure: intent.exposure,
        expected_photos: quality.expected_photos,
        ground_checks: intent.ground_checks.clone(),
        rtk_expected: true,
        quality,
        profiles: tags,
        sortie: None,
    };
    Ok(PlannedWorldCapture {
        photos,
        home: (grid_profiles && !follows).then(|| plan_point(home)),
        issues,
        step: WorldCaptureStep {
            path: Some(CapturePath {
                planned_for: intent.clone(),
                passes,
                manifest,
                segments,
                sorties,
            }),
            intent,
            sortie: 0,
        },
    })
}

fn check_battery(battery: CaptureBattery) -> Result<(), PlanIssue> {
    let within = |field: &str, value: f64, range: &RangeInclusive<f64>| {
        if range.contains(&value) {
            Ok(())
        } else {
            Err(out_of_range(field, value, *range.start(), *range.end()))
        }
    };
    within("flight_time_s", battery.flight_time_s, &FLIGHT_TIME_S)?;
    within(
        "cruise_speed_mps",
        battery.cruise_speed_mps,
        &CRUISE_SPEED_MPS,
    )?;
    within(
        "min_percent",
        f64::from(battery.reserve.min_percent),
        &RESERVE_PERCENT,
    )
}

fn utmk(p: crate::plan::PlanPoint) -> Utmk {
    to_utmk(lonlat(p))
}

/// A grid pass as the plan stores it.
fn grid_pass(pass: &PassPlan, frame: AltitudeFrame, trigger: CaptureTrigger) -> CapturePass {
    CapturePass {
        view: pass.view,
        alt: PlanAltitude {
            m: pass.alt_m,
            frame,
        },
        gimbal_pitch_deg: pass.pitch_deg,
        photo: match trigger {
            CaptureTrigger::Distance { .. } => PhotoTrigger::Distance {
                m: pass.photo_distance_m,
            },
            CaptureTrigger::Time { s } => PhotoTrigger::Time { s },
        },
        speed_mps: pass.speed_mps,
        line_spacing_m: pass.line_spacing_m,
        lines: pass
            .lines
            .iter()
            .map(|line| CaptureLine {
                from: plan_point(line.from),
                to: plan_point(line.to),
                gimbal_yaw_deg: line.gimbal_yaw_deg,
                nose_deg: None,
            })
            .collect(),
    }
}

/// A grid photo, its height set once the ground is read.
fn grid_photo(photo: &PassPhoto, profile: ProfileTag) -> Photo {
    Photo {
        at: photo.at,
        amsl_m: f64::NAN,
        heading_deg: photo.camera_heading_deg,
        pitch_deg: photo.pitch_deg,
        profile,
    }
}

fn end(alt: PlanAltitude, ground: f64, home_ground: f64) -> End {
    let (over_home_m, agl_m) = match alt.frame {
        AltitudeFrame::Relative => (alt.m, home_ground + alt.m - ground),
        AltitudeFrame::Terrain => (alt.m + ground - home_ground, alt.m),
        AltitudeFrame::Amsl => (alt.m - home_ground, alt.m - ground),
    };
    End { over_home_m, agl_m }
}

/// Kept photos on a grid of [`SAME_PLACE_M`] cells.
#[derive(Default)]
struct Places {
    cells: HashMap<(i64, i64, i64), Vec<Photo>>,
}

impl Places {
    fn cell(photo: &Photo) -> (i64, i64, i64) {
        let at = |v: f64| (v / SAME_PLACE_M).floor() as i64;
        (at(photo.at.x), at(photo.at.y), at(photo.amsl_m))
    }

    fn has(&self, photo: &Photo) -> bool {
        let (x, y, z) = Self::cell(photo);
        (-1..=1).any(|dx| {
            (-1..=1).any(|dy| {
                (-1..=1).any(|dz| {
                    self.cells
                        .get(&(x + dx, y + dy, z + dz))
                        .is_some_and(|near| near.iter().any(|other| same(photo, other)))
                })
            })
        })
    }

    fn add(&mut self, photo: &Photo) {
        self.cells
            .entry(Self::cell(photo))
            .or_default()
            .push(*photo);
    }
}

fn same(a: &Photo, b: &Photo) -> bool {
    let d = [a.at.x - b.at.x, a.at.y - b.at.y, a.amsl_m - b.amsl_m];
    let turn = ((a.heading_deg - b.heading_deg + 180.0).rem_euclid(360.0) - 180.0).abs();
    (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() <= SAME_PLACE_M
        && (a.pitch_deg - b.pitch_deg).abs() <= SAME_ANGLE_DEG
        && turn <= SAME_ANGLE_DEG
}

/// The ground report and the wall report as one, `taken` photos expected.
fn union(
    ground: Option<CaptureQuality>,
    walls: Option<CaptureQuality>,
    taken: usize,
) -> CaptureQuality {
    let mut quality = CaptureQuality {
        surfaces: Vec::new(),
        gaps: Vec::new(),
        expected_photos: u32::try_from(taken).unwrap_or(u32::MAX),
        meets_targets: true,
        rings: Vec::new(),
    };
    for part in [ground, walls].into_iter().flatten() {
        quality.surfaces.extend(part.surfaces);
        quality.gaps.extend(part.gaps);
        quality.rings.extend(part.rings);
        quality.meets_targets &= part.meets_targets;
    }
    quality
}

/// One `above_altitude_limit` per profile with a waypoint above the limit, at its highest, or
/// `altitude_limit_unknown` when the limit cannot be read.
async fn altitude_issues(world: &CaptureWorld, kept: &[Flown]) -> Vec<PlanIssue> {
    let Ok(limit) = world.limit.max_agl().await else {
        return vec![issue(PlanIssueCode::AltitudeLimitUnknown, json!({}))];
    };
    let limit_m = f64::from(limit.get());
    let mut highest: Vec<(ProfileTag, crate::plan::PlanPoint, f64)> = Vec::new();
    for f in kept {
        for (line, ends) in f.pass.lines.iter().zip(&f.ends) {
            for (at, end) in [line.from, line.to].into_iter().zip(ends) {
                if end.agl_m <= limit_m {
                    continue;
                }
                match highest.iter_mut().find(|(tag, ..)| *tag == f.profile) {
                    Some(top) if top.2 >= end.agl_m => {}
                    Some(top) => *top = (f.profile, at, end.agl_m),
                    None => highest.push((f.profile, at, end.agl_m)),
                }
            }
        }
    }
    highest
        .into_iter()
        .map(|(profile, point, agl_m)| {
            issue(
                PlanIssueCode::AboveAltitudeLimit,
                json!({
                    "profile": profile, "point": point, "agl_m": agl_m, "limit_m": limit.get(),
                }),
            )
        })
        .collect()
}

/// Lines of one pass, flown together.
type Chunk = (usize, Range<usize>);

/// One flight's chunks in flight order, and its time when a battery is given.
struct Sortie {
    chunks: Vec<Chunk>,
    estimated_s: Option<f64>,
}

/// The sorties, each a run of chunks in flight order, and its time when a battery is given.
fn split(
    kept: &[Flown],
    home: Utmk,
    battery: Option<CaptureBattery>,
) -> Result<Vec<Sortie>, PlanIssue> {
    let mut atoms: Vec<Vec<Chunk>> = Vec::new();
    for (n, f) in kept.iter().enumerate() {
        if f.structure.is_some() {
            let entry = f.pass.view == PassView::Transit
                && kept.get(n + 1).is_some_and(|next| {
                    next.structure.is_some() && next.pass.view != PassView::Transit
                });
            let follows_building = n > 0 && kept[n - 1].structure.is_some();
            match atoms.last_mut() {
                Some(atom) if follows_building && !entry => atom.push((n, 0..f.pass.lines.len())),
                _ => atoms.push(vec![(n, 0..f.pass.lines.len())]),
            }
        } else {
            atoms.extend((0..f.pass.lines.len()).map(|line| vec![(n, line..line + 1)]));
        }
    }
    let usable_s =
        battery.map(|b| b.flight_time_s * (100.0 - f64::from(b.reserve.min_percent)) / 100.0);
    let judge = |chunks: &[Chunk]| -> Result<Option<f64>, PlanIssue> {
        let items = items(kept, chunks);
        if items > MAX_MISSION_ITEMS {
            return Err(issue(
                PlanIssueCode::SortieOverBattery,
                json!({ "items": items, "max": MAX_MISSION_ITEMS }),
            ));
        }
        let (Some(battery), Some(usable_s)) = (battery, usable_s) else {
            return Ok(None);
        };
        let needed_s = flight_time(kept, chunks, home, battery.cruise_speed_mps);
        if needed_s > usable_s {
            return Err(issue(
                PlanIssueCode::SortieOverBattery,
                json!({ "needed_s": needed_s, "usable_s": usable_s }),
            ));
        }
        Ok(Some(needed_s))
    };
    let mut sorties = Vec::new();
    let mut current: Vec<Chunk> = Vec::new();
    let mut time = None;
    for atom in atoms {
        let mut candidate = current.clone();
        candidate.extend(atom.iter().cloned());
        match judge(&candidate) {
            Ok(t) => {
                current = candidate;
                time = t;
            }
            Err(refusal) if current.is_empty() => return Err(refusal),
            Err(_) => {
                sorties.push(Sortie {
                    chunks: std::mem::take(&mut current),
                    estimated_s: time,
                });
                time = judge(&atom)?;
                current = atom;
            }
        }
    }
    if !current.is_empty() {
        sorties.push(Sortie {
            chunks: current,
            estimated_s: time,
        });
    }
    Ok(sorties)
}

/// The mission items `chunks` expand to, the sortie's takeoff and return included.
fn items(kept: &[Flown], chunks: &[Chunk]) -> usize {
    SORTIE_ITEMS
        + sortie_passes(kept, chunks)
            .iter()
            .map(|(_, pass)| pass_item_count(pass))
            .sum::<usize>()
}

/// The passes `chunks` fly, consecutive chunks of one pass flying as one pass.
fn sortie_passes(kept: &[Flown], chunks: &[Chunk]) -> Vec<(ProfileTag, CapturePass)> {
    let mut passes: Vec<(ProfileTag, CapturePass)> = Vec::new();
    let mut last: Option<usize> = None;
    for (n, lines) in chunks {
        let f = &kept[*n];
        match last {
            Some(m) if m == *n => {
                let (_, pass) = passes.last_mut().expect("a pass to extend");
                pass.lines.extend_from_slice(&f.pass.lines[lines.clone()]);
            }
            _ => passes.push((
                f.profile,
                CapturePass {
                    lines: f.pass.lines[lines.clone()].to_vec(),
                    ..f.pass.clone()
                },
            )),
        }
        last = Some(*n);
    }
    passes
}

/// Takeoff at home, the chunks' lines in order, and back home to land: at the cruise speed, and
/// at the pass's own speed along the lines of a time-triggered pass that flies slower.
fn flight_time(kept: &[Flown], chunks: &[Chunk], home: Utmk, cruise_mps: f64) -> f64 {
    let mut points: Vec<Xyz> = Vec::new();
    let mut slow_s = 0.0;
    for (n, lines) in chunks {
        let f = &kept[*n];
        for k in lines.clone() {
            let line = &f.pass.lines[k];
            let [a, b] = [utmk(line.from), utmk(line.to)];
            let [ea, eb] = f.ends[k];
            for point in [
                Xyz {
                    p: a,
                    z: ea.over_home_m,
                },
                Xyz {
                    p: b,
                    z: eb.over_home_m,
                },
            ] {
                if points.last() != Some(&point) {
                    points.push(point);
                }
            }
            if let Some(speed) = f.pass.speed_mps.filter(|s| *s < cruise_mps) {
                slow_s += (b.x - a.x).hypot(b.y - a.y) * (1.0 / speed - 1.0 / cruise_mps);
            }
        }
    }
    let (Some(first), Some(last)) = (points.first().copied(), points.last().copied()) else {
        return 0.0;
    };
    points.insert(
        0,
        Xyz {
            p: home,
            z: first.z,
        },
    );
    points.push(Xyz { p: home, z: last.z });
    profile_time(&FlightDynamics::cruising(cruise_mps), &points) + slow_s
}

/// The passes sortie by sortie, a pass split between sorties becoming one per sortie, with the
/// segments and sorties over them.
fn rebuild(
    kept: &[Flown],
    sorties: &[Sortie],
    tags: &[ProfileTag],
    merged: &HashMap<ProfileTag, u32>,
) -> (Vec<CapturePass>, Vec<CaptureSegment>, Vec<SortieSplit>) {
    let mut passes: Vec<CapturePass> = Vec::new();
    let mut profiles: Vec<ProfileTag> = Vec::new();
    let mut splits = Vec::with_capacity(sorties.len());
    for Sortie {
        chunks,
        estimated_s,
    } in sorties
    {
        let first = passes.len();
        for (profile, pass) in sortie_passes(kept, chunks) {
            profiles.push(profile);
            passes.push(pass);
        }
        splits.push(SortieSplit {
            first_pass: count(first),
            passes: count(passes.len() - first),
            items: count(items(kept, chunks)),
            estimated_s: *estimated_s,
        });
    }
    let segments = tags
        .iter()
        .map(|&profile| {
            let first = profiles.iter().position(|p| *p == profile);
            CaptureSegment {
                profile,
                first_pass: count(first.unwrap_or(passes.len())),
                passes: count(profiles.iter().filter(|p| **p == profile).count()),
                merged_photos: merged.get(&profile).copied().unwrap_or(0),
            }
        })
        .collect();
    (passes, segments, splits)
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo(x: f64, heading_deg: f64, pitch_deg: f64) -> Photo {
        Photo {
            at: Utmk { x, y: 0.0 },
            amsl_m: 100.0,
            heading_deg,
            pitch_deg,
            profile: ProfileTag::Nadir,
        }
    }

    #[test]
    fn same_place_within_a_metre_and_five_degrees() {
        let mut places = Places::default();
        places.add(&photo(0.0, 358.0, -90.0));
        assert!(
            places.has(&photo(0.9, 2.0, -86.0)),
            "across north and 4 degrees down"
        );
        assert!(!places.has(&photo(1.1, 358.0, -90.0)), "too far");
        assert!(!places.has(&photo(0.0, 10.0, -90.0)), "turned");
        assert!(!places.has(&photo(0.0, 358.0, -80.0)), "tilted");
    }

    #[test]
    fn profiles_fly_in_kind_order() {
        let mut tags = vec![
            ProfileTag::QualityGuidedRevisit,
            ProfileTag::BuildingOrbit,
            ProfileTag::FiveDirOblique,
            ProfileTag::CrossGrid,
            ProfileTag::Nadir,
        ];
        tags.sort();
        assert_eq!(
            tags,
            [
                ProfileTag::Nadir,
                ProfileTag::CrossGrid,
                ProfileTag::FiveDirOblique,
                ProfileTag::BuildingOrbit,
                ProfileTag::QualityGuidedRevisit,
            ]
        );
    }
}
