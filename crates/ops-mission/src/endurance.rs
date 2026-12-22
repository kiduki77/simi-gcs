//! Mission flight time and battery (spec MIS-33): how long one vehicle flies one lane and how much
//! of its battery is left at touchdown, from the vehicle's design. A warning only; nothing else
//! reads it. `POST /api/ops/v1/missions/endurance`.
//!
//! - Time follows the fleet survey's flight model: legs speed up to the vehicle's speed and slow
//!   at corners, climbs go at 3 m/s and descents at 1.5 m/s. A hold, a speed change or a climb in
//!   place stops the vehicle. Return to launch flies home at the altitude it is at.
//! - The battery gives the design's hover current for the whole flight: a multirotor at survey
//!   speeds draws about its hover power, and the design has no drag values to say more.
//! - Wind keeps the vehicle's speed through the air, so a leg into the wind takes longer over the
//!   ground. Holds and climbs are as without wind.
//! - A design without the battery capacity or the hover current, or a mission this model cannot
//!   follow, is not judged. Nothing is filled in.

use std::collections::HashMap;
use std::f64::consts::TAU;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use design_api::VehicleDesign;
use ops_api::Sysid;
use ops_api::link::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_geo::{LonLat, to_utmk};
use simi_http::{ApiError, AssistantClass, Audit, Auth, HttpError, Role, RouteSpec, Routes};
use simi_mavlink::Firmware;
use simi_mavlink::WireItem;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use utoipa::ToSchema;

use crate::expand::{Expanded, OrderedMission, expand};
use crate::http::{MissionFirmware, blocking};
use crate::plan::{MissionPlan, PlanPoint};
use crate::survey::fleet::dynamics::{FlightDynamics, leg_times, straight_time};
use crate::survey::fleet::geom::{Xy, dist};
use crate::validate::PlanIssue;

/// ArduCopter `WPNAV_SPEED` 1000 cm/s.
const ARDUCOPTER_SPEED_MPS: f64 = 10.0;
/// PX4 `MPC_XY_CRUISE`.
const PX4_SPEED_MPS: f64 = 5.0;
/// The landing reserve warned below when the plan sets no battery reserve.
pub const DEFAULT_RESERVE_FLOOR_PCT: f64 = 20.0;
/// Items walked before giving up, so a jump with a huge repeat count cannot hold a thread.
const MAX_VISITS: usize = 1_000_000;

/// A steady wind over the whole flight.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(try_from = "WindFields")]
#[schema(as = EnduranceWind)]
pub struct Wind {
    /// 0 to 30.
    speed_mps: f64,
    /// 0 to under 360, clockwise from true north, where the wind comes from.
    from_deg: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WindFields {
    speed_mps: f64,
    from_deg: f64,
}

impl TryFrom<WindFields> for Wind {
    type Error = &'static str;

    fn try_from(fields: WindFields) -> Result<Wind, &'static str> {
        Wind::new(fields.speed_mps, fields.from_deg)
            .ok_or("wind is 0 to 30 m/s from 0 to under 360 degrees")
    }
}

impl Wind {
    pub const MAX_SPEED_MPS: f64 = 30.0;

    pub fn new(speed_mps: f64, from_deg: f64) -> Option<Wind> {
        ((0.0..=Self::MAX_SPEED_MPS).contains(&speed_mps) && (0.0..360.0).contains(&from_deg))
            .then_some(Wind {
                speed_mps,
                from_deg,
            })
    }

    /// Where the air moves, east and north, in m/s.
    fn toward(self) -> Xy {
        let (east, north) = self.from_deg.to_radians().sin_cos();
        Xy {
            x: -east * self.speed_mps,
            y: -north * self.speed_mps,
        }
    }
}

/// An evidence grade of a design value, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = EnduranceBasis)]
pub enum Basis {
    Estimated,
    Datasheet,
    LogCalibrated,
    TestVerified,
}

impl Basis {
    /// The grade of a `{ value, basis }` item. A value without a known grade is an estimate.
    fn of(item: Option<&Value>) -> Basis {
        match item
            .and_then(|item| item.get("basis"))
            .and_then(Value::as_str)
        {
            Some("datasheet") => Basis::Datasheet,
            Some("log_calibrated") => Basis::LogCalibrated,
            Some("test_verified") => Basis::TestVerified,
            _ => Basis::Estimated,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = EnduranceSpeedSource)]
pub enum SpeedSource {
    /// The design's `WPNAV_SPEED` (ArduPilot) or `MPC_XY_CRUISE` (PX4).
    Design,
    /// The firmware's default for that parameter.
    FirmwareDefault,
}

/// The speed legs fly at until the mission changes it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
#[schema(as = EnduranceVehicleSpeed)]
pub struct VehicleSpeed {
    pub mps: f64,
    pub source: SpeedSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Endurance {
    /// Takeoff to touchdown.
    pub flight_s: f64,
    /// Battery left at touchdown, percent of its capacity. Below 0 when it runs out first.
    pub reserve_pct: f64,
    /// The weaker grade of the battery capacity and the hover current.
    pub basis: Basis,
    pub vehicle_speed: VehicleSpeed,
}

/// Why there is no estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
#[schema(as = EnduranceNotJudged)]
pub enum NotJudged {
    /// The vehicle has no linked design.
    NoDesign,
    BatteryUnknown,
    /// More than one battery: the design does not say how they are connected.
    BatteryArrangementUnknown,
    CapacityUnknown,
    HoverCurrentUnknown,
    /// The mission does not start with a takeoff from a position.
    NoTakeoff,
    /// An item's altitude is above sea level or the ground, not above home.
    AltitudeNotRelative {
        item: usize,
    },
    CommandUnknown {
        item: usize,
        command: u32,
    },
    /// Holds or loops until stopped.
    Endless {
        item: usize,
    },
    /// The items run out with the vehicle in the air.
    NeverLands,
    /// The wind is as fast as the vehicle across or against the leg to this item.
    WindExceedsSpeed {
        item: usize,
    },
    /// Jumps make the flight longer than the walk follows.
    TooLong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = EnduranceWarning)]
pub enum Warning {
    /// The battery runs out before touchdown.
    Exhausted,
    /// Touchdown is below the reserve floor, so the battery failsafe may end the mission first.
    BelowReserve,
}

pub fn warning(reserve_pct: f64, floor_pct: f64) -> Option<Warning> {
    if reserve_pct < 0.0 {
        Some(Warning::Exhausted)
    } else if reserve_pct < floor_pct {
        Some(Warning::BelowReserve)
    } else {
        None
    }
}

/// How long `mission` flies and what it leaves of the battery of a vehicle built to `design`.
pub fn estimate(
    mission: &OrderedMission,
    design: &VehicleDesign,
    wind: Option<Wind>,
) -> Result<Endurance, NotJudged> {
    let battery = Battery::of(design)?;
    let vehicle_speed = vehicle_speed(mission.firmware, design);
    let flight_s = fly(&mission.items, vehicle_speed.mps, wind)?;
    Ok(Endurance {
        flight_s,
        reserve_pct: 100.0 * (1.0 - flight_s * battery.hover_a / battery.capacity_as),
        basis: battery.basis,
        vehicle_speed,
    })
}

struct Battery {
    capacity_as: f64,
    hover_a: f64,
    basis: Basis,
}

impl Battery {
    fn of(design: &VehicleDesign) -> Result<Battery, NotJudged> {
        let part = design.battery.as_ref().ok_or(NotJudged::BatteryUnknown)?;
        let line = design
            .parts
            .iter()
            .find(|line| &line.part == part)
            .ok_or(NotJudged::BatteryUnknown)?;
        if line.quantity != 1 {
            return Err(NotJudged::BatteryArrangementUnknown);
        }
        let capacity = line.entry.items.get("capacity_ah");
        let capacity_ah = capacity
            .and_then(|item| item.get("value"))
            .and_then(Value::as_f64)
            .filter(|ah| ah.is_finite() && *ah > 0.0)
            .ok_or(NotJudged::CapacityUnknown)?;
        let hover_a = design
            .summary
            .hover_current_a
            .ok_or(NotJudged::HoverCurrentUnknown)?;
        Ok(Battery {
            capacity_as: capacity_ah * 3600.0,
            hover_a,
            basis: Basis::of(capacity).min(Basis::of(design.values.get("hover_current_a"))),
        })
    }
}

fn vehicle_speed(firmware: Firmware, design: &VehicleDesign) -> VehicleSpeed {
    let (params, name, per_mps, default) = match firmware {
        Firmware::ArduPilot => (
            &design.params.ardupilot,
            "WPNAV_SPEED",
            100.0,
            ARDUCOPTER_SPEED_MPS,
        ),
        Firmware::Px4 => (&design.params.px4, "MPC_XY_CRUISE", 1.0, PX4_SPEED_MPS),
    };
    params
        .iter()
        .find(|(param, _)| param.as_str() == name)
        .map(|(_, value)| value / per_mps)
        .filter(|mps| mps.is_finite() && *mps > 0.0)
        .map_or(
            VehicleSpeed {
                mps: default,
                source: SpeedSource::FirmwareDefault,
            },
            |mps| VehicleSpeed {
                mps,
                source: SpeedSource::Design,
            },
        )
}

/// A position and its altitude above home.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Xyz {
    p: Xy,
    z: f64,
}

/// The items in flight order, jumps followed as ArduPilot counts them: a jump goes back as many
/// times as its repeat count, then on.
fn fly(items: &[Expanded], speed: f64, wind: Option<Wind>) -> Result<f64, NotJudged> {
    let home = items
        .first()
        .filter(|first| first.item.command == MavCmd::MAV_CMD_NAV_TAKEOFF)
        .map(|first| position(&first.item, 0))
        .transpose()?
        .flatten()
        .ok_or(NotJudged::NoTakeoff)?;
    let mut flight = Flight {
        speed,
        wind: wind.map(Wind::toward),
        here: Xyz { p: home, z: 0.0 },
        run: Vec::new(),
        flight_s: 0.0,
    };
    let mut jumps_left: HashMap<usize, u32> = HashMap::new();
    let mut at = 0;
    for _ in 0..MAX_VISITS {
        let Some(expanded) = items.get(at) else {
            return Err(NotJudged::NeverLands);
        };
        let item = &expanded.item;
        let [p1, p2, p3, _] = item.params.map(f64::from);
        let target = |flight: &Flight| -> Result<Xyz, NotJudged> {
            Ok(Xyz {
                p: position(item, at)?.unwrap_or(flight.here.p),
                z: f64::from(item.z),
            })
        };
        match item.command {
            MavCmd::MAV_CMD_NAV_TAKEOFF => {
                position(item, at)?;
                flight.climb_to(f64::from(item.z).max(flight.here.z))?;
            }
            MavCmd::MAV_CMD_NAV_WAYPOINT | MavCmd::MAV_CMD_NAV_LOITER_TIME => {
                flight.fly_to(target(&flight)?, at);
                flight.hold(p1)?;
            }
            MavCmd::MAV_CMD_NAV_LOITER_TURNS => {
                flight.fly_to(target(&flight)?, at);
                flight.hold(p1.abs() * TAU * p3.abs() / flight.speed)?;
            }
            MavCmd::MAV_CMD_NAV_LOITER_TO_ALT => flight.fly_to(target(&flight)?, at),
            MavCmd::MAV_CMD_NAV_LOITER_UNLIM => return Err(NotJudged::Endless { item: at }),
            MavCmd::MAV_CMD_NAV_LAND => {
                let above = Xyz {
                    z: flight.here.z,
                    ..target(&flight)?
                };
                flight.fly_to(above, at);
                flight.climb_to(0.0)?;
                return Ok(flight.flight_s);
            }
            MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH => {
                let above_home = Xyz {
                    p: home,
                    z: flight.here.z,
                };
                flight.fly_to(above_home, at);
                flight.climb_to(0.0)?;
                return Ok(flight.flight_s);
            }
            MavCmd::MAV_CMD_NAV_DELAY if p1 >= 0.0 => flight.hold(p1)?,
            MavCmd::MAV_CMD_DO_CHANGE_SPEED => {
                if p2 > 0.0 {
                    flight.stop()?;
                    flight.speed = p2;
                }
            }
            MavCmd::MAV_CMD_DO_JUMP if p2 < 0.0 => return Err(NotJudged::Endless { item: at }),
            MavCmd::MAV_CMD_DO_JUMP if p1 >= 0.0 && (p1 as usize) < items.len() => {
                let left = jumps_left.entry(at).or_insert(p2 as u32);
                if *left > 0 {
                    *left -= 1;
                    at = p1 as usize;
                    continue;
                }
            }
            command if moves_nothing(command) => {}
            command => {
                return Err(NotJudged::CommandUnknown {
                    item: at,
                    command: command as u32,
                });
            }
        }
        at += 1;
    }
    Err(NotJudged::TooLong)
}

#[expect(deprecated, reason = "the missions Simi sends still use DO_SET_ROI")]
fn moves_nothing(command: MavCmd) -> bool {
    matches!(
        command,
        MavCmd::MAV_CMD_CONDITION_YAW
            | MavCmd::MAV_CMD_DO_SET_ROI
            | MavCmd::MAV_CMD_DO_MOUNT_CONTROL
            | MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST
            | MavCmd::MAV_CMD_IMAGE_START_CAPTURE
            | MavCmd::MAV_CMD_IMAGE_STOP_CAPTURE
            | MavCmd::MAV_CMD_VIDEO_START_CAPTURE
            | MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE
    )
}

/// The item's position, `None` for an item that keeps the vehicle's.
fn position(item: &WireItem, at: usize) -> Result<Option<Xy>, NotJudged> {
    if item.frame != MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT {
        return Err(NotJudged::AltitudeNotRelative { item: at });
    }
    Ok((item.x != 0 || item.y != 0).then(|| {
        to_utmk(LonLat {
            lon: f64::from(item.y) / 1e7,
            lat: f64::from(item.x) / 1e7,
        })
    }))
}

struct Flight {
    speed: f64,
    /// Where the air moves, m/s.
    wind: Option<Xy>,
    here: Xyz,
    /// Points flown through since the vehicle last stopped, from where it stopped, each with the
    /// item it flies to.
    run: Vec<(Xyz, usize)>,
    flight_s: f64,
}

impl Flight {
    fn dynamics(&self) -> FlightDynamics {
        FlightDynamics::cruising(self.speed)
    }

    fn fly_to(&mut self, to: Xyz, item: usize) {
        if self.run.is_empty() {
            self.run.push((self.here, item));
        }
        self.run.push((to, item));
        self.here = to;
    }

    /// A hold of 0 flies on without stopping.
    fn hold(&mut self, s: f64) -> Result<(), NotJudged> {
        if s > 0.0 {
            self.stop()?;
            self.flight_s += s;
        }
        Ok(())
    }

    fn climb_to(&mut self, z: f64) -> Result<(), NotJudged> {
        self.stop()?;
        self.flight_s += self.vertical_s(z - self.here.z);
        self.here.z = z;
        Ok(())
    }

    fn vertical_s(&self, dz: f64) -> f64 {
        let dynamics = self.dynamics();
        let rate = if dz > 0.0 {
            dynamics.climb_speed_ms
        } else {
            dynamics.descent_speed_ms
        };
        dz.abs() / rate
    }

    /// Times the run: level stretches with their corners, and each leg that changes altitude as
    /// the longer of its horizontal and vertical time.
    fn stop(&mut self) -> Result<(), NotJudged> {
        let run = std::mem::take(&mut self.run);
        let mut level: Vec<(Xyz, usize)> = Vec::new();
        for pair in run.windows(2) {
            let ((a, _), (b, item)) = (pair[0], pair[1]);
            if (b.z - a.z).abs() < 1e-6 {
                if level.is_empty() {
                    level.push(pair[0]);
                }
                level.push(pair[1]);
                continue;
            }
            self.time_level(&std::mem::take(&mut level))?;
            let horizontal = straight_time(&self.dynamics(), dist(a.p, b.p))
                * self.wind_factor(a.p, b.p, item)?;
            self.flight_s += horizontal.max(self.vertical_s(b.z - a.z));
        }
        self.time_level(&level)
    }

    fn time_level(&mut self, run: &[(Xyz, usize)]) -> Result<(), NotJudged> {
        let points: Vec<Xy> = run.iter().map(|(point, _)| point.p).collect();
        let times = leg_times(&self.dynamics(), &points);
        for (pair, time) in run.windows(2).zip(times) {
            self.flight_s += time * self.wind_factor(pair[0].0.p, pair[1].0.p, pair[1].1)?;
        }
        Ok(())
    }

    /// How much longer the leg takes over the ground than in still air.
    fn wind_factor(&self, a: Xy, b: Xy, item: usize) -> Result<f64, NotJudged> {
        let length = dist(a, b);
        let Some(wind) = self.wind.filter(|_| length > 0.0) else {
            return Ok(1.0);
        };
        let (x, y) = ((b.x - a.x) / length, (b.y - a.y) / length);
        let along = wind.x * x + wind.y * y;
        let across = wind.x * y - wind.y * x;
        let still = self.speed * self.speed - across * across;
        let ground = along + still.max(0.0).sqrt();
        if still <= 0.0 || ground <= 0.0 {
            return Err(NotJudged::WindExceedsSpeed { item });
        }
        Ok(self.speed / ground)
    }
}

/// The vehicle design the registry links to a vehicle.
pub trait EnduranceDesigns: Send + Sync {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<VehicleDesign>, DesignUnavailable>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesignUnavailable;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EnduranceRequest {
    pub plan: MissionPlan,
    /// `null` for a plan without lanes.
    pub lane: Option<String>,
    pub firmware: MissionFirmware,
    pub launch: PlanPoint,
    /// The vehicle whose design is used, 1 to 250.
    pub sysid: u8,
    pub wind: Option<Wind>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum EnduranceResult {
    Estimated {
        endurance: Endurance,
        /// The plan's battery reserve, or 20 when it sets none.
        reserve_floor_pct: f64,
        warning: Option<Warning>,
    },
    NotJudged(NotJudged),
    /// The lane does not expand.
    Rejected {
        issues: Vec<PlanIssue>,
    },
}

/// `POST /missions/endurance`, for `/api/ops/v1`.
pub fn routes(designs: Arc<dyn EnduranceDesigns>) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(estimate_endurance),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the plan"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(designs)
}

/// Estimates one lane's flight time and landing battery for the vehicle's linked design. A plan
/// that does not expand, and an estimate that cannot be made, are 200s that say so.
#[utoipa::path(
    post,
    path = "/missions/endurance",
    request_body = EnduranceRequest,
    responses(
        (status = 200, body = EnduranceResult),
        (status = 422, description = "`unprocessable_entity`: a sysid outside 1 to 250 or a wind out of range"),
        (status = 503, description = "`service_unavailable`: the linked design could not be read"),
    )
)]
async fn estimate_endurance(
    State(designs): State<Arc<dyn EnduranceDesigns>>,
    Json(body): Json<EnduranceRequest>,
) -> Result<Json<EnduranceResult>, ApiError> {
    let sysid =
        Sysid::new(body.sysid).ok_or(HttpError::Status(StatusCode::UNPROCESSABLE_ENTITY))?;
    let design = designs
        .linked(sysid)
        .await
        .map_err(|DesignUnavailable| HttpError::Status(StatusCode::SERVICE_UNAVAILABLE))?;
    let floor_pct = body
        .plan
        .safety
        .battery
        .map_or(DEFAULT_RESERVE_FLOOR_PCT, |battery| {
            f64::from(battery.min_percent)
        });
    let result = blocking(move || {
        let firmware = Firmware::from(body.firmware);
        let mission = match expand(&body.plan, firmware, body.lane.as_deref(), body.launch) {
            Ok(mission) => mission,
            Err(issues) => return EnduranceResult::Rejected { issues },
        };
        let Some(design) = design else {
            return EnduranceResult::NotJudged(NotJudged::NoDesign);
        };
        match estimate(&mission, &design, body.wind) {
            Ok(endurance) => EnduranceResult::Estimated {
                warning: warning(endurance.reserve_pct, floor_pct),
                endurance,
                reserve_floor_pct: floor_pct,
            },
            Err(reason) => EnduranceResult::NotJudged(reason),
        }
    })
    .await;
    Ok(Json(result))
}
