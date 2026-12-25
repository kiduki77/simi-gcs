//! One field GCS for the G4-35 in-flight analysis tests: PX4 vehicles fly distance-triggered
//! world captures over a 120 m by 100 m site, and the analyser hears them through synthetic frames
//! on tokio's paused clock, held off auto-advance (`freeze`), or for the assembly's tests on a
//! clock only the play moves. A flight is a list of [`Event`]s in arrival order; a test edits the
//! list (drops, duplicates, injects) before it plays it, and the clock moves exactly as the events
//! say.
//!
//! The standard capture is a nadir lawnmower of three lines north and south, at x = 0, 50 and 100
//! m east of the site's south-west corner, from 60 m south of the site to 60 m north of it, 50 m
//! above flat ground, one photo every 10 m. Its middle line turns the trigger off at y = 80 and on
//! again at y = 20 (wire items, as the SITL scenario does): the ground around (50, 50) is the only
//! place the capture missed. A nadir photo covers 75 m across and 50 m along the line, so the
//! middle band from x = 37.5 to 62.5 is seen by the middle line alone.
//!
//! Shared with `apps/simi-gcs` through `#[path]`, so it names no crate `simi-gcs` lacks:
//! `world-api` and `capture-quality` types are reached through `ops_records` or built from JSON.
//!
//! Wiring only: a later change to how the analyser is built may change this file, never what a
//! fake records or answers.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use ops_api::{
    AnchorFeed, Clock, ClockAnchor, FixType, IdentityState, LinkId, MissionState, Stamp, Sysid,
};
use ops_records::field_analysis::{
    CapturePlan, FieldAnalysisSettings, FieldGround, FieldGroundAnswer, GroundModel, LonLatBounds,
    ReshootBasis, ReshootRequest, ReshootSink, SinkAnswer,
};
use ops_records::in_flight::{
    FlightCapture, FlownItem, InFlightAnalyses, InFlightAnalysis, InFlightParts, InFlightPlan,
    InFlightPlans, InFlightState, LiveFrame, LiveInput, LiveMessage, LiveTrigger, RunHook,
};
use serde_json::{Value, json};
use simi_geo::{LonLat, ValidPolygon};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{mpsc, watch};
use tower::ServiceExt;

pub const PREFIX: &str = "/api/ops/v1";
pub const SYSID: u8 = 3;
pub const UPLOAD_ID: i64 = 41;
pub const DIGEST: &str = "intent-live";
pub const GCS_ID: &str = "gcs-field-1";
/// The site, metres east and north of its south-west corner.
pub const SITE_W: f64 = 120.0;
pub const SITE_H: f64 = 100.0;
pub const GROUND_AMSL_M: f64 = 100.0;
/// Sea level above the ellipsoid under the site, as the vehicle's `alt_ellipsoid` reports it.
pub const N_M: f64 = 25.0;
pub const AGL_M: f64 = 50.0;
pub const SPEED_MPS: f64 = 5.0;
/// The speed of a [`Item::Fast`] leg.
pub const FAST_MPS: f64 = 20.0;
pub const TRIGGER_M: f64 = 10.0;
/// Half the diagonal of a nadir photo's footprint at [`AGL_M`]: 0.5 * hypot(75, 50) m. Both the
/// candidate reach and a nadir span's unknown reach.
pub const NADIR_REACH_M: f64 = 45.07;
/// The tick of the synthetic telemetry: position, attitude and gimbal every tick.
pub const TICK_US: u64 = 100_000;
/// A shutter fires this long after the tick that crossed its distance.
pub const SHUTTER_AFTER_US: u64 = 40_000;
/// The FC boot time of the first frame.
pub const BOOT_US: u64 = 60_000_000;
/// The GCS wall clock when a rig starts: 2026-12-24T01:00:00Z.
pub const WALL_START_MS: i64 = 1_798_074_000_000;
/// Where the vehicle takes off and lands, in site metres.
pub const HOME: (f64, f64) = (0.0, -150.0);
pub const TRUSTED: LinkId = LinkId::new(1);
pub const OTHER_LINK: LinkId = LinkId::new(2);
pub const AUTOPILOT: u8 = 1;

const M_PER_DEG_LAT: f64 = 111_320.0;

// MAVLink command numbers.
pub const NAV_WAYPOINT: u32 = 16;
pub const NAV_RTL: u32 = 20;
pub const NAV_TAKEOFF: u32 = 22;
pub const DO_MOUNT_CONTROL: u32 = 205;
pub const DO_SET_CAM_TRIGG_DIST: u32 = 206;
pub const IMAGE_START_CAPTURE: u32 = 2000;
pub const IMAGE_STOP_CAPTURE: u32 = 2001;
/// GIMBAL_DEVICE_FLAGS ROLL_LOCK | PITCH_LOCK | YAW_IN_VEHICLE_FRAME.
pub const GIMBAL_FLAGS: u16 = 4 | 8 | 32;

pub fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

// ---------------------------------------------------------------------------------------------
// The site.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Site {
    /// `(lat, lon)` of the south-west corner.
    pub origin: (f64, f64),
}

impl Site {
    pub const SEOUL: Site = Site {
        origin: (37.5, 127.0),
    };

    /// `(lat, lon)` of the point `x` metres east and `y` metres north of the corner.
    pub fn local(&self, x: f64, y: f64) -> (f64, f64) {
        let lat = self.origin.0 + y / M_PER_DEG_LAT;
        let lon = self.origin.1 + x / (M_PER_DEG_LAT * self.origin.0.to_radians().cos());
        (lat, lon)
    }

    /// Metres east and north of the corner.
    pub fn xy(&self, lat: f64, lon: f64) -> (f64, f64) {
        let y = (lat - self.origin.0) * M_PER_DEG_LAT;
        let x = (lon - self.origin.1) * M_PER_DEG_LAT * self.origin.0.to_radians().cos();
        (x, y)
    }

    pub fn polygon(&self) -> ValidPolygon {
        let corner = |x: f64, y: f64| {
            let (lat, lon) = self.local(x, y);
            LonLat { lon, lat }
        };
        ValidPolygon::from_ring(vec![
            corner(0.0, 0.0),
            corner(SITE_W, 0.0),
            corner(SITE_W, SITE_H),
            corner(0.0, SITE_H),
        ])
        .expect("the site is a valid polygon")
    }

    pub fn plan(&self) -> CapturePlan {
        CapturePlan {
            upload_id: UPLOAD_ID,
            intent_digest: DIGEST.to_owned(),
            site: self.polygon(),
            basis: basis(),
            sortie_of: None,
            reshoot: false,
            reshoot_round: None,
        }
    }
}

/// The mapping camera of the capture: 13.2 by 8.8 mm, 8.8 mm lens, 5472 by 3648 px.
pub fn basis() -> ReshootBasis {
    serde_json::from_value(json!({
        "camera": {
            "label": "test__mapper", "sensor_width_mm": 13.2, "sensor_height_mm": 8.8,
            "focal_length_mm": 8.8, "image_width_px": 5472, "image_height_px": 3648,
        },
        "exposure": { "shutter_max_s": 0.002, "iso_max": 800 },
        "targets": {
            "gsd_m_per_px": 0.02, "front_overlap": 0.8, "side_overlap": 0.6,
            "min_views": 3, "stereo_angle_deg": [8.0, 60.0],
        },
    }))
    .expect("a reshoot basis")
}

/// Distance from `p` to the segment `a`-`b`, site metres.
pub fn to_segment(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    (p.0 - (a.0 + t * dx)).hypot(p.1 - (a.1 + t * dy))
}

// ---------------------------------------------------------------------------------------------
// Missions.

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Item {
    Takeoff,
    Waypoint {
        x: f64,
        y: f64,
    },
    /// A waypoint flown at [`FAST_MPS`].
    Fast {
        x: f64,
        y: f64,
    },
    Gimbal {
        pitch_deg: f64,
        yaw_deg: f64,
    },
    /// DO_SET_CAM_TRIGG_DIST; 0 stops the trigger.
    TriggerDistance {
        m: f64,
    },
    ImageStart {
        s: f64,
    },
    ImageStop,
    Rtl,
}

/// The standard nadir pass: three lines, the middle one cut from y = 80 to y = 20 when `cut`.
pub fn nadir_pass(cut: bool) -> Vec<Item> {
    let mut pass = vec![
        Item::Gimbal {
            pitch_deg: -90.0,
            yaw_deg: 0.0,
        },
        Item::Waypoint { x: 0.0, y: -60.0 },
        Item::TriggerDistance { m: TRIGGER_M },
        Item::Waypoint { x: 0.0, y: 160.0 },
        Item::Waypoint { x: 50.0, y: 160.0 },
        Item::Waypoint { x: 50.0, y: 80.0 },
    ];
    if cut {
        pass.push(Item::TriggerDistance { m: 0.0 });
    }
    pass.push(Item::Waypoint { x: 50.0, y: 20.0 });
    if cut {
        pass.push(Item::TriggerDistance { m: TRIGGER_M });
    }
    pass.extend([
        Item::Waypoint { x: 50.0, y: -60.0 },
        Item::Waypoint { x: 100.0, y: -60.0 },
        Item::Waypoint { x: 100.0, y: 160.0 },
        Item::TriggerDistance { m: 0.0 },
    ]);
    pass
}

/// One line flown with the gimbal at `pitch_deg`, from `from` to `to`, its own trigger on and off.
pub fn line_pass(pitch_deg: f64, from: (f64, f64), to: (f64, f64)) -> Vec<Item> {
    vec![
        Item::Gimbal {
            pitch_deg,
            yaw_deg: 90.0,
        },
        Item::Waypoint {
            x: from.0,
            y: from.1,
        },
        Item::TriggerDistance { m: TRIGGER_M },
        Item::Waypoint { x: to.0, y: to.1 },
        Item::TriggerDistance { m: 0.0 },
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mission {
    pub items: Vec<Item>,
    /// The analysed capture's wire seqs.
    pub span: RangeInclusive<u32>,
}

impl Mission {
    /// Take off, the passes, then away from the site and home.
    pub fn of(passes: Vec<Vec<Item>>) -> Mission {
        Mission::with_tail(
            passes,
            vec![
                Item::Waypoint { x: 220.0, y: 200.0 },
                Item::Waypoint {
                    x: 220.0,
                    y: -150.0,
                },
                Item::Rtl,
            ],
        )
    }

    /// Take off, the passes, then `tail`.
    pub fn with_tail(passes: Vec<Vec<Item>>, tail: Vec<Item>) -> Mission {
        let mut items = vec![Item::Takeoff];
        let first = items.len() as u32;
        for pass in passes {
            items.extend(pass);
        }
        let last = items.len() as u32 - 1;
        items.extend(tail);
        Mission {
            items,
            span: first..=last,
        }
    }

    /// The standard capture, its middle line cut.
    pub fn standard() -> Mission {
        Mission::of(vec![nadir_pass(true)])
    }

    pub fn wire(&self, site: &Site) -> Vec<FlownItem> {
        self.items
            .iter()
            .enumerate()
            .map(|(seq, item)| flown(seq as u32, *item, site))
            .collect()
    }

    pub fn capture(&self, site: &Site) -> FlightCapture {
        FlightCapture {
            plan: site.plan(),
            trigger: LiveTrigger::Distance { m: TRIGGER_M },
            wire: self.wire(site),
            span: self.span.clone(),
            agl_m: (AGL_M, AGL_M),
        }
    }
}

fn flown(seq: u32, item: Item, site: &Site) -> FlownItem {
    let command = |command: u32, params: [f64; 4]| FlownItem {
        seq,
        frame: 2,
        command,
        param1: Some(params[0]),
        param2: Some(params[1]),
        param3: Some(params[2]),
        param4: Some(params[3]),
        x: 0,
        y: 0,
        z: Some(0.0),
    };
    let nav = |command: u32, at: (f64, f64)| {
        let (lat, lon) = site.local(at.0, at.1);
        FlownItem {
            seq,
            frame: 3,
            command,
            param1: Some(0.0),
            param2: Some(0.0),
            param3: Some(0.0),
            param4: None,
            x: (lat * 1e7).round() as i32,
            y: (lon * 1e7).round() as i32,
            z: Some(AGL_M),
        }
    };
    match item {
        Item::Takeoff => nav(NAV_TAKEOFF, HOME),
        Item::Waypoint { x, y } | Item::Fast { x, y } => nav(NAV_WAYPOINT, (x, y)),
        Item::Gimbal { pitch_deg, yaw_deg } => FlownItem {
            z: Some(2.0),
            ..command(DO_MOUNT_CONTROL, [pitch_deg, 0.0, yaw_deg, 0.0])
        },
        Item::TriggerDistance { m } => command(DO_SET_CAM_TRIGG_DIST, [m, 0.0, 0.0, 0.0]),
        Item::ImageStart { s } => command(IMAGE_START_CAPTURE, [0.0, s, 0.0, 0.0]),
        Item::ImageStop => command(IMAGE_STOP_CAPTURE, [0.0; 4]),
        Item::Rtl => nav(NAV_RTL, HOME),
    }
}

// ---------------------------------------------------------------------------------------------
// Flights.

/// What a played event is.
#[derive(Debug, Clone, PartialEq)]
pub enum What {
    Frame(LiveMessage),
    /// A TIMESYNC anchor taken at the event's FC time.
    Anchor {
        sigma_ns: u64,
    },
    Lagged(u64),
}

/// One input in arrival order. `t_us` is the FC boot time it arrives at; the clock moves to it.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub t_us: u64,
    pub sysid: u8,
    pub link: LinkId,
    pub component: u8,
    pub identity: IdentityState,
    pub what: What,
    /// `arm`, `capture_end`, `disarm`, `shutter`.
    pub tag: Option<&'static str>,
}

impl Event {
    pub fn trigger_seq(&self) -> Option<u32> {
        match &self.what {
            What::Frame(LiveMessage::CameraTrigger { seq, .. }) => Some(*seq),
            _ => None,
        }
    }

    pub fn is_position(&self) -> bool {
        matches!(&self.what, What::Frame(LiveMessage::GlobalPosition { .. }))
    }

    pub fn is_attitude(&self) -> bool {
        matches!(&self.what, What::Frame(LiveMessage::Attitude { .. }))
    }

    pub fn is_gimbal(&self) -> bool {
        matches!(&self.what, What::Frame(LiveMessage::GimbalAttitude { .. }))
    }

    pub fn is_gps(&self) -> bool {
        matches!(&self.what, What::Frame(LiveMessage::GpsRaw { .. }))
    }
}

/// A shutter the generator fired: where the vehicle truly was.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shot {
    pub seq: u32,
    pub t_us: u64,
    pub x: f64,
    pub y: f64,
    /// Its index in [`Flight::events`].
    pub event: usize,
}

#[derive(Debug, Clone)]
pub struct FlightConfig {
    pub sysid: u8,
    pub site: Site,
    pub mission: Mission,
    /// Roll, pitch and yaw of the vehicle all flight, radians.
    pub attitude: [f32; 3],
    /// GIMBAL_DEVICE_ATTITUDE_STATUS at the commanded angles every tick.
    pub gimbal_status: bool,
    /// GPS_RAW_INT carries `alt_ellipsoid`.
    pub alt_ellipsoid: bool,
    pub fix: FixType,
    /// MISSION_CURRENT says `complete` after the last item.
    pub complete_state: bool,
    /// The FC sends CAMERA_TRIGGER.
    pub shutters: bool,
    /// The GCS hears the vehicle disarmed before it arms.
    pub arm_seen: bool,
    /// Ticks on the ground before the arm.
    pub preamble_ticks: u32,
}

impl Default for FlightConfig {
    fn default() -> Self {
        FlightConfig {
            sysid: SYSID,
            site: Site::SEOUL,
            mission: Mission::standard(),
            attitude: [0.0; 3],
            gimbal_status: true,
            alt_ellipsoid: true,
            fix: FixType::RtkFixed,
            complete_state: true,
            shutters: true,
            arm_seen: true,
            preamble_ticks: 30,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Flight {
    pub config: FlightConfig,
    pub events: Vec<Event>,
    pub shots: Vec<Shot>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Shutter {
    Off,
    Distance { m: f64, moved: f64, now: bool },
    Time { every_us: u64, next_us: u64 },
}

struct Sim {
    config: FlightConfig,
    t_us: u64,
    ticks: u64,
    at: (f64, f64),
    agl: f64,
    armed: bool,
    current: u16,
    gimbal: (f64, f64),
    shutter: Shutter,
    seq: u32,
    events: Vec<Event>,
    shots: Vec<Shot>,
    capture_end_tagged: bool,
    complete: bool,
}

impl Sim {
    fn push(&mut self, t_us: u64, what: What, tag: Option<&'static str>) {
        self.events.push(Event {
            t_us,
            sysid: self.config.sysid,
            link: TRUSTED,
            component: AUTOPILOT,
            identity: IdentityState::Ok,
            what,
            tag,
        });
    }

    fn frame(&mut self, message: LiveMessage) {
        self.push(self.t_us, What::Frame(message), None);
    }

    fn mission_current(&mut self, state: MissionState) {
        let span_end = *self.config.mission.span.end();
        let past = u32::from(self.current) > span_end
            || (state == MissionState::Complete && u32::from(self.current) >= span_end);
        let tag = (past && !self.capture_end_tagged).then_some("capture_end");
        if tag.is_some() {
            self.capture_end_tagged = true;
        }
        self.push(
            self.t_us,
            What::Frame(LiveMessage::MissionCurrent {
                seq: self.current,
                state,
            }),
            tag,
        );
    }

    fn heartbeat(&mut self, tag: Option<&'static str>) {
        self.push(
            self.t_us,
            What::Frame(LiveMessage::Heartbeat { armed: self.armed }),
            tag,
        );
    }

    /// One tick: the frames of now, then a move of `step_m` toward `to`, a shutter inside it when
    /// one is due. Returns whether `to` was reached.
    fn tick(&mut self, to: Option<(f64, f64)>, speed: f64, climb: f64) -> bool {
        let (lat, lon) = self.config.site.local(self.at.0, self.at.1);
        let (next, reached) = match to {
            Some(to) => {
                let (dx, dy) = (to.0 - self.at.0, to.1 - self.at.1);
                let left = dx.hypot(dy);
                let step = speed * TICK_US as f64 / 1e6;
                if left <= step {
                    (to, true)
                } else {
                    (
                        (self.at.0 + dx / left * step, self.at.1 + dy / left * step),
                        false,
                    )
                }
            }
            None => (self.at, true),
        };
        let dt = TICK_US as f64 / 1e6;
        let (vx, vy) = ((next.1 - self.at.1) / dt, (next.0 - self.at.0) / dt);
        let ms = (self.t_us / 1000) as u32;
        self.frame(LiveMessage::GlobalPosition {
            time_boot_ms: ms,
            lat_e7: (lat * 1e7).round() as i32,
            lon_e7: (lon * 1e7).round() as i32,
            alt_mm: ((GROUND_AMSL_M + self.agl) * 1000.0).round() as i32,
            relative_alt_mm: (self.agl * 1000.0).round() as i32,
            vx: (vx * 100.0).round() as i16,
            vy: (vy * 100.0).round() as i16,
            vz: (-climb * 100.0).round() as i16,
        });
        let [roll, pitch, yaw] = self.config.attitude;
        self.frame(LiveMessage::Attitude {
            time_boot_ms: ms,
            roll,
            pitch,
            yaw,
        });
        if self.config.gimbal_status {
            let q = gimbal_q(self.gimbal.0, self.gimbal.1);
            self.frame(LiveMessage::GimbalAttitude {
                time_boot_ms: ms,
                q: q.map(|v| v as f32),
                flags: GIMBAL_FLAGS,
            });
        }
        if self.ticks.is_multiple_of(2) {
            self.frame(LiveMessage::GpsRaw {
                time_usec: self.t_us,
                fix: self.config.fix,
                alt_ellipsoid_mm: self
                    .config
                    .alt_ellipsoid
                    .then(|| ((GROUND_AMSL_M + N_M + self.agl) * 1000.0).round() as i32),
                h_acc_mm: Some(20),
                v_acc_mm: Some(30),
            });
        }
        if self.ticks.is_multiple_of(10) {
            self.heartbeat(None);
            if self.armed {
                self.mission_current(if self.complete {
                    MissionState::Complete
                } else {
                    MissionState::Active
                });
            }
        }
        if self.ticks.is_multiple_of(50) {
            self.push(
                self.t_us,
                What::Anchor {
                    sigma_ns: 2_000_000,
                },
                None,
            );
        }
        let moved = (next.0 - self.at.0).hypot(next.1 - self.at.1);
        let fire = match &mut self.shutter {
            Shutter::Off => false,
            Shutter::Distance { m, moved: acc, now } => {
                *acc += moved;
                let fire = *now || *acc >= *m;
                if fire {
                    *now = false;
                    *acc = 0.0;
                }
                fire
            }
            Shutter::Time { every_us, next_us } => {
                let fire = self.t_us + SHUTTER_AFTER_US >= *next_us;
                if fire {
                    *next_us += *every_us;
                }
                fire
            }
        };
        if fire && self.config.shutters {
            let k = SHUTTER_AFTER_US as f64 / TICK_US as f64;
            let at = (
                self.at.0 + (next.0 - self.at.0) * k,
                self.at.1 + (next.1 - self.at.1) * k,
            );
            self.seq += 1;
            let t_us = self.t_us + SHUTTER_AFTER_US;
            self.shots.push(Shot {
                seq: self.seq,
                t_us,
                x: at.0,
                y: at.1,
                event: self.events.len(),
            });
            self.push(
                t_us,
                What::Frame(LiveMessage::CameraTrigger {
                    time_usec: t_us,
                    seq: self.seq,
                }),
                Some("shutter"),
            );
        }
        self.at = next;
        self.agl = (self.agl + climb * dt).clamp(0.0, AGL_M);
        self.t_us += TICK_US;
        self.ticks += 1;
        reached
    }

    fn fly(&mut self, to: (f64, f64), speed: f64) {
        while !self.tick(Some(to), speed, 0.0) {}
    }

    fn climb(&mut self, rate: f64) {
        for _ in 0..(AGL_M / rate.abs() * 10.0).ceil() as u32 {
            self.tick(None, 0.0, rate);
        }
    }
}

/// `[w, x, y, z]` of a camera turned `yaw_deg` then pitched `pitch_deg`.
pub fn gimbal_q(pitch_deg: f64, yaw_deg: f64) -> [f64; 4] {
    let (p, y) = (pitch_deg.to_radians() / 2.0, yaw_deg.to_radians() / 2.0);
    [
        p.cos() * y.cos(),
        -p.sin() * y.sin(),
        p.sin() * y.cos(),
        p.cos() * y.sin(),
    ]
}

/// `[w, x, y, z]`, body to NED, of roll, pitch and yaw (ZYX).
pub fn euler_q(roll: f64, pitch: f64, yaw: f64) -> [f64; 4] {
    let (cr, sr) = ((roll / 2.0).cos(), (roll / 2.0).sin());
    let (cp, sp) = ((pitch / 2.0).cos(), (pitch / 2.0).sin());
    let (cy, sy) = ((yaw / 2.0).cos(), (yaw / 2.0).sin());
    [
        cr * cp * cy + sr * sp * sy,
        sr * cp * cy - cr * sp * sy,
        cr * sp * cy + sr * cp * sy,
        cr * cp * sy - sr * sp * cy,
    ]
}

/// Whether two unit quaternions are the same rotation within `tol` (q and -q are).
pub fn same_rotation(a: [f64; 4], b: [f64; 4], tol: f64) -> bool {
    let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    (1.0 - dot.abs()) < tol
}

impl Flight {
    pub fn fly(config: FlightConfig) -> Flight {
        let mut sim = Sim {
            t_us: BOOT_US,
            ticks: 0,
            at: HOME,
            agl: 0.0,
            armed: false,
            current: 0,
            gimbal: (-90.0, 0.0),
            shutter: Shutter::Off,
            seq: 0,
            events: Vec::new(),
            shots: Vec::new(),
            capture_end_tagged: false,
            complete: false,
            config,
        };
        if sim.config.arm_seen {
            for _ in 0..sim.config.preamble_ticks {
                sim.tick(None, 0.0, 0.0);
            }
        }
        sim.armed = true;
        sim.heartbeat(Some("arm"));
        let items = sim.config.mission.items.clone();
        let last = items.len() - 1;
        for (seq, item) in items.into_iter().enumerate() {
            match item {
                Item::Takeoff => {
                    sim.current = seq as u16;
                    sim.mission_current(MissionState::Active);
                    sim.climb(10.0);
                }
                Item::Waypoint { x, y } | Item::Fast { x, y } => {
                    sim.current = seq as u16;
                    sim.mission_current(MissionState::Active);
                    let speed = if matches!(item, Item::Fast { .. }) {
                        FAST_MPS
                    } else {
                        SPEED_MPS
                    };
                    sim.fly((x, y), speed);
                }
                Item::Gimbal { pitch_deg, yaw_deg } => sim.gimbal = (pitch_deg, yaw_deg),
                Item::TriggerDistance { m } => {
                    sim.shutter = if m > 0.0 {
                        Shutter::Distance {
                            m,
                            moved: 0.0,
                            now: true,
                        }
                    } else {
                        Shutter::Off
                    };
                }
                Item::ImageStart { s } => {
                    sim.shutter = Shutter::Time {
                        every_us: (s * 1e6) as u64,
                        next_us: sim.t_us,
                    };
                }
                Item::ImageStop => sim.shutter = Shutter::Off,
                Item::Rtl => {
                    sim.current = seq as u16;
                    sim.mission_current(MissionState::Active);
                    sim.fly(HOME, SPEED_MPS);
                }
            }
            if seq == last {
                sim.current = seq as u16;
                if sim.config.complete_state {
                    sim.complete = true;
                    sim.mission_current(MissionState::Complete);
                }
            }
        }
        sim.shutter = Shutter::Off;
        sim.climb(-10.0);
        sim.armed = false;
        sim.heartbeat(Some("disarm"));
        for _ in 0..20 {
            sim.tick(None, 0.0, 0.0);
        }
        Flight {
            config: sim.config,
            events: sim.events,
            shots: sim.shots,
        }
    }

    /// The standard capture of vehicle [`SYSID`] over [`Site::SEOUL`].
    pub fn standard() -> Flight {
        Flight::fly(FlightConfig::default())
    }

    pub fn capture(&self) -> FlightCapture {
        self.config.mission.capture(&self.config.site)
    }

    pub fn plan(&self) -> InFlightPlan {
        InFlightPlan::Capture(Box::new(self.capture()))
    }

    /// The index of the first event tagged `tag`.
    pub fn tagged(&self, tag: &str) -> usize {
        self.events
            .iter()
            .position(|e| e.tag == Some(tag))
            .unwrap_or_else(|| panic!("no {tag} event"))
    }

    pub fn shot(&self, seq: u32) -> Shot {
        *self.shots.iter().find(|s| s.seq == seq).expect("a shot")
    }

    /// The shots taken within `radius` m of `at`.
    pub fn shots_near(&self, at: (f64, f64), radius: f64) -> Vec<Shot> {
        self.shots
            .iter()
            .filter(|s| (s.x - at.0).hypot(s.y - at.1) <= radius)
            .copied()
            .collect()
    }

    /// The shots on the line `x`, between `y0` and `y1`.
    pub fn shots_on(&self, x: f64, y0: f64, y1: f64) -> Vec<Shot> {
        self.shots
            .iter()
            .filter(|s| (s.x - x).abs() < 0.5 && s.y >= y0.min(y1) && s.y <= y0.max(y1))
            .copied()
            .collect()
    }

    /// The flight without the CAMERA_TRIGGER frames of `seqs`.
    pub fn without_shutters(&self, seqs: &HashSet<u32>) -> Vec<Event> {
        self.events
            .iter()
            .filter(|e| e.trigger_seq().is_none_or(|seq| !seqs.contains(&seq)))
            .cloned()
            .collect()
    }

    /// The events of the flight with another vehicle's interleaved, in arrival order.
    pub fn merged(&self, other: &Flight) -> Vec<Event> {
        let mut events: Vec<Event> = self.events.iter().chain(&other.events).cloned().collect();
        events.sort_by_key(|e| e.t_us);
        events
    }
}

/// The site metres of a cell or target's `at`.
pub fn cell_xy(site: &Site, at: &Value) -> (f64, f64) {
    site.xy(
        at["lat"].as_f64().expect("a lat"),
        at["lon"].as_f64().expect("a lon"),
    )
}

/// Every judged cell of the analysis, as site metres.
pub fn judged_cells(site: &Site, analysis: &InFlightAnalysis) -> Vec<(f64, f64)> {
    let Some(map) = &analysis.quality_map else {
        return Vec::new();
    };
    let map = serde_json::to_value(map).expect("a quality map serializes");
    map["cells"]
        .as_array()
        .expect("cells")
        .iter()
        .map(|cell| cell_xy(site, &cell["at"]))
        .collect()
}

/// The centroid of every target of a request, as site metres.
pub fn target_centroids(site: &Site, request: &ReshootRequest) -> Vec<(f64, f64)> {
    let request = serde_json::to_value(request).expect("a request serializes");
    request["targets"]
        .as_array()
        .expect("targets")
        .iter()
        .map(|target| cell_xy(site, &target["centroid"]))
        .collect()
}

/// Inside the middle band the cut left: x 30 to 70, y 25 to 75.
pub fn in_cut_band(p: (f64, f64)) -> bool {
    (30.0..=70.0).contains(&p.0) && (25.0..=75.0).contains(&p.1)
}

// ---------------------------------------------------------------------------------------------
// Fakes.

/// The analyser's clock: tokio's paused clock since the rig started, or, when not paused, the
/// time the play has moved it.
pub struct TestClock {
    mono: std::time::Instant,
    tokio: Option<tokio::time::Instant>,
    played: Mutex<Duration>,
}

impl TestClock {
    pub fn paused() -> TestClock {
        TestClock {
            mono: std::time::Instant::now(),
            tokio: Some(tokio::time::Instant::now()),
            played: Mutex::new(Duration::ZERO),
        }
    }

    pub fn manual() -> TestClock {
        TestClock {
            tokio: None,
            ..TestClock::paused()
        }
    }

    pub async fn advance(&self, by: Duration) {
        match self.tokio {
            Some(_) => tokio::time::advance(by).await,
            None => *self.played.lock().unwrap() += by,
        }
    }
}

impl Clock for TestClock {
    fn now(&self) -> Stamp {
        let moved = match self.tokio {
            Some(start) => tokio::time::Instant::now() - start,
            None => *self.played.lock().unwrap(),
        };
        Stamp {
            wall: SystemTime::UNIX_EPOCH + Duration::from_millis(WALL_START_MS as u64) + moved,
            mono: self.mono + moved,
        }
    }
}

pub fn wall_ms(stamp: &Stamp) -> i64 {
    stamp
        .wall
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn wall_ns(stamp: &Stamp) -> i64 {
    stamp
        .wall
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}

/// Holds off tokio's auto-advance while it lives: a blocking task in flight does that.
pub struct Freeze {
    _thaw: std::sync::mpsc::Sender<()>,
}

pub fn freeze() -> Freeze {
    let (thaw, thawed) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || {
        let _ = thawed.recv();
    });
    Freeze { _thaw: thaw }
}

/// Lets every task that can run, run, including work another thread finishes in that time.
pub async fn settle() {
    let started = std::time::Instant::now();
    let mut turns = 0;
    while turns < 200 || started.elapsed() < Duration::from_millis(10) {
        tokio::task::yield_now().await;
        turns += 1;
    }
}

#[derive(Default)]
pub struct FakePlans {
    plans: Mutex<HashMap<u8, InFlightPlan>>,
    calls: Mutex<Vec<(u8, i64)>>,
}

impl FakePlans {
    pub fn set(&self, sysid: u8, plan: InFlightPlan) {
        self.plans.lock().unwrap().insert(sysid, plan);
    }

    pub fn calls(&self) -> Vec<(u8, i64)> {
        self.calls.lock().unwrap().clone()
    }
}

impl InFlightPlans for FakePlans {
    fn of_flight(&self, sysid: Sysid, armed_at_ms: i64) -> BoxFuture<'_, InFlightPlan> {
        self.calls.lock().unwrap().push((sysid.get(), armed_at_ms));
        let plan = self
            .plans
            .lock()
            .unwrap()
            .get(&sysid.get())
            .cloned()
            .unwrap_or(InFlightPlan::Unknown);
        Box::pin(async move { plan })
    }
}

pub struct Flat(pub f64);

impl GroundModel for Flat {
    fn height_ellipsoid_m(&self, _: LonLat) -> Option<f64> {
        Some(self.0)
    }
}

/// Flat ground at [`GROUND_AMSL_M`] plus [`N_M`] above the ellipsoid.
pub struct FlatGround;

impl FieldGround for FlatGround {
    fn over(&self, _: LonLatBounds) -> BoxFuture<'_, FieldGroundAnswer> {
        Box::pin(async {
            FieldGroundAnswer {
                ground: Arc::new(Flat(GROUND_AMSL_M + N_M)),
                partial: false,
            }
        })
    }
}

/// Reshoot intake that records every request and answers as scripted, `received` by default.
#[derive(Default)]
pub struct FakeSink {
    submitted: Mutex<Vec<ReshootRequest>>,
    answers: Mutex<Vec<SinkAnswer>>,
    calls: watch::Sender<usize>,
}

impl FakeSink {
    pub fn answer(&self, answers: impl IntoIterator<Item = SinkAnswer>) {
        self.answers.lock().unwrap().extend(answers);
    }

    pub fn submitted(&self) -> Vec<ReshootRequest> {
        self.submitted.lock().unwrap().clone()
    }

    pub fn calls(&self) -> usize {
        *self.calls.borrow()
    }

    pub async fn until_submitted(&self, count: usize) {
        self.calls
            .subscribe()
            .wait_for(|calls| *calls >= count)
            .await
            .unwrap();
    }
}

impl ReshootSink for FakeSink {
    fn submit(&self, request: ReshootRequest) -> BoxFuture<'_, SinkAnswer> {
        self.submitted.lock().unwrap().push(request);
        let answer = {
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() {
                SinkAnswer::Received
            } else {
                answers.remove(0)
            }
        };
        self.calls.send_modify(|calls| *calls += 1);
        Box::pin(async move { answer })
    }
}

/// The run hook: logs every run start and holds the ones a test asks it to.
#[derive(Default)]
pub struct RunGate {
    held: Mutex<HashSet<u8>>,
    released: Condvar,
    log: Mutex<Vec<u8>>,
    entered: Mutex<Option<mpsc::UnboundedSender<u8>>>,
}

impl RunGate {
    /// The next run of `sysid` waits in the hook until [`RunGate::release`].
    pub fn hold(&self, sysid: u8) {
        self.held.lock().unwrap().insert(sysid);
    }

    pub fn release(&self, sysid: u8) {
        self.held.lock().unwrap().remove(&sysid);
        self.released.notify_all();
    }

    /// Every run start so far, by sysid.
    pub fn log(&self) -> Vec<u8> {
        self.log.lock().unwrap().clone()
    }

    /// Run starts from now on.
    pub fn entries(&self) -> mpsc::UnboundedReceiver<u8> {
        let (send, receive) = mpsc::unbounded_channel();
        *self.entered.lock().unwrap() = Some(send);
        receive
    }

    fn hook(self: &Arc<Self>) -> RunHook {
        let gate = Arc::clone(self);
        Arc::new(move |sysid: Sysid| {
            let sysid = sysid.get();
            gate.log.lock().unwrap().push(sysid);
            if let Some(entered) = &*gate.entered.lock().unwrap() {
                let _ = entered.send(sysid);
            }
            let mut held = gate.held.lock().unwrap();
            while held.contains(&sysid) {
                held = gate.released.wait(held).unwrap();
            }
        })
    }
}

struct Session;

impl Authenticator for Session {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 7,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct NoSession;

impl Authenticator for NoSession {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async { Ok(None) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

// ---------------------------------------------------------------------------------------------
// The GCS.

/// Applied to every frame before the analyser takes it: the assembly's decoding, for its tests.
pub type Decode = Arc<dyn Fn(LiveFrame) -> Option<LiveFrame> + Send + Sync>;

pub struct RigConfig {
    pub cores: u32,
    pub gcs_id: &'static str,
    /// `gcs.db` with the audit table; a fresh one when `None`.
    pub store: Option<Store>,
    /// The reshoot sink; [`Rig::sink`] when `None`.
    pub sink: Option<Arc<dyn ReshootSink>>,
    pub decode: Option<Decode>,
    /// On tokio's paused clock, held off auto-advance. Otherwise only the play moves the clock and
    /// the analyser's own timers run on real time.
    pub paused: bool,
}

impl Default for RigConfig {
    fn default() -> Self {
        RigConfig {
            cores: 8,
            gcs_id: GCS_ID,
            store: None,
            sink: None,
            decode: None,
            paused: true,
        }
    }
}

pub struct Rig {
    pub analyses: InFlightAnalyses,
    pub store: Store,
    pub plans: Arc<FakePlans>,
    pub sink: Arc<FakeSink>,
    pub settings: Arc<Mutex<FieldAnalysisSettings>>,
    pub clock: Arc<TestClock>,
    pub gate: Arc<RunGate>,
    decode: Option<Decode>,
    /// The FC time of the last event played, across plays.
    played_to: Mutex<Option<u64>>,
    router: Router,
    anonymous: Router,
    _dir: TempDir,
    _freeze: Option<Freeze>,
}

/// What a play saw: the wall stamp of each tagged event, the first of each tag.
pub type Tags = HashMap<&'static str, Stamp>;

impl Rig {
    pub async fn new() -> Rig {
        Rig::with(RigConfig::default()).await
    }

    pub async fn with(config: RigConfig) -> Rig {
        let freeze = config.paused.then(freeze);
        let dir = tempfile::tempdir().unwrap();
        let store = match config.store {
            Some(store) => store,
            None => {
                let store = Store::open(&dir.path().join("gcs.db")).unwrap();
                store
                    .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
                    .await
                    .unwrap();
                store
            }
        };
        let plans = Arc::new(FakePlans::default());
        let sink = Arc::new(FakeSink::default());
        let settings = Arc::new(Mutex::new(FieldAnalysisSettings::default()));
        let clock = Arc::new(if config.paused {
            TestClock::paused()
        } else {
            TestClock::manual()
        });
        let gate = Arc::new(RunGate::default());
        let read = Arc::clone(&settings);
        let analyses = InFlightAnalyses::start(InFlightParts {
            store: store.clone(),
            plans: Arc::clone(&plans) as Arc<dyn InFlightPlans>,
            ground: Arc::new(FlatGround),
            sink: config
                .sink
                .unwrap_or_else(|| Arc::clone(&sink) as Arc<dyn ReshootSink>),
            gcs_id: config.gcs_id.to_owned(),
            settings: Arc::new(move || read.lock().unwrap().clone()),
            clock: Arc::clone(&clock) as Arc<dyn Clock>,
            cores: config.cores,
            on_run: Some(gate.hook()),
        });
        let router = |auth: Arc<dyn Authenticator>| {
            Api::new(ApiContext::new(store.clone(), auth))
                .nest(PREFIX, ops_records::in_flight_routes(analyses.clone()))
                .into_parts()
                .0
        };
        Rig {
            router: router(Arc::new(Session)),
            anonymous: router(Arc::new(NoSession)),
            analyses,
            store,
            plans,
            sink,
            settings,
            clock,
            gate,
            decode: config.decode,
            played_to: Mutex::new(None),
            _dir: dir,
            _freeze: freeze,
        }
    }

    pub fn set_auto(&self, auto: bool) {
        self.settings.lock().unwrap().auto = auto;
    }

    /// Feeds every event in order, the clock moved to each one's time first. A later play goes on
    /// from where the last one stopped.
    pub async fn play(&self, events: &[Event]) -> Tags {
        let mut tags = Tags::new();
        let mut last: Option<u64> = *self.played_to.lock().unwrap();
        for event in events {
            if let Some(last) = last
                && event.t_us > last
            {
                self.clock
                    .advance(Duration::from_micros(event.t_us - last))
                    .await;
            }
            last = Some(last.map_or(event.t_us, |last| last.max(event.t_us)));
            let now = self.clock.now();
            if let Some(tag) = event.tag {
                tags.entry(tag).or_insert(now);
            }
            let input = match &event.what {
                What::Frame(message) => {
                    let frame = LiveFrame {
                        sysid: sysid(event.sysid),
                        link: event.link,
                        component: event.component,
                        identity: event.identity.clone(),
                        received: now,
                        message: message.clone(),
                    };
                    let frame = match &self.decode {
                        Some(decode) => match decode(frame) {
                            Some(frame) => frame,
                            None => continue,
                        },
                        None => frame,
                    };
                    LiveInput::Frame(Box::new(frame))
                }
                What::Anchor { sigma_ns } => LiveInput::Anchor(AnchorFeed::Anchor(ClockAnchor {
                    sysid: sysid(event.sysid),
                    link: event.link,
                    fc_boot_ns: event.t_us * 1000,
                    utc_ns: wall_ns(&now),
                    sigma_ns: *sigma_ns,
                    received: now,
                })),
                What::Lagged(frames) => LiveInput::Lagged(*frames),
            };
            self.analyses.feed(input).await;
        }
        *self.played_to.lock().unwrap() = last;
        tags
    }

    /// The vehicle's analysis once `done` holds of it.
    pub async fn until(
        &self,
        sysid: u8,
        done: impl Fn(&InFlightAnalysis) -> bool,
    ) -> InFlightAnalysis {
        let mut book = self.analyses.subscribe();
        let book = book
            .wait_for(|book| book.get(&sysid).is_some_and(&done))
            .await
            .expect("the analyser runs");
        book[&sysid].clone()
    }

    /// The vehicle's analysis once it has filed its request or ended without one.
    pub async fn ended(&self, sysid: u8) -> InFlightAnalysis {
        self.until(sysid, |a| {
            a.request.is_some()
                || matches!(
                    a.state,
                    InFlightState::NoReshootNeeded | InFlightState::NotAnalysable
                )
        })
        .await
    }

    pub async fn audits(&self, kind: &'static str) -> Vec<Value> {
        self.store
            .read(move |conn| {
                let mut rows = conn
                    .prepare("SELECT params_json FROM audit_events WHERE kind = ?1 ORDER BY id")?;
                let read = rows
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(read)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|params| serde_json::from_str(&params).unwrap())
            .collect()
    }

    /// `GET` with an operator's session.
    pub async fn get(&self, path: &str) -> (u16, Value) {
        call(&self.router, path).await
    }

    /// `GET` with no session.
    pub async fn get_anonymous(&self, path: &str) -> (u16, Value) {
        call(&self.anonymous, path).await
    }
}

async fn call(router: &Router, path: &str) -> (u16, Value) {
    let request = Request::builder()
        .method("GET")
        .uri(format!("{PREFIX}{path}"))
        .header("host", "localhost")
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
