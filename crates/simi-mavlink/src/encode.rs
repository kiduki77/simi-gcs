//! Command builders. Every MAV_CMD number and param layout the GCS sends lives here, so the ops
//! crates name what they want and never touch MAVLink numbers.
//!
//! A command that carries a global position exists only as [`CommandInt`]: it takes a
//! [`GlobalPoint`], and [`CommandLong`] has no constructor that does.

use mavlink::dialects::ardupilotmega::{
    COMMAND_INT_DATA, COMMAND_LONG_DATA, GimbalManagerFlags, MavCmd, MavDoRepositionFlags,
    MavFrame, MavMessage, MavModeFlag,
};

use crate::modes::{CustomModeLayout, SettableMode};
use crate::profile::Firmware;

/// The system and component a command is addressed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Target {
    pub system: u8,
    pub component: u8,
}

/// A global position as the 1e-7 degree integers COMMAND_INT carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlobalPoint {
    lat_e7: i32,
    lon_e7: i32,
}

impl GlobalPoint {
    /// `None` unless both values are finite and within ±90° and ±180°.
    pub fn from_degrees(lat: f64, lon: f64) -> Option<Self> {
        let in_range = |value: f64, limit: f64| value.is_finite() && value.abs() <= limit;
        if !in_range(lat, 90.0) || !in_range(lon, 180.0) {
            return None;
        }
        // Python's round() is half-to-even, and the old GCS rounded with it.
        let e7 = |degrees: f64| (degrees * 1e7).round_ties_even() as i32;
        Some(Self {
            lat_e7: e7(lat),
            lon_e7: e7(lon),
        })
    }

    pub fn lat_e7(self) -> i32 {
        self.lat_e7
    }

    pub fn lon_e7(self) -> i32 {
        self.lon_e7
    }
}

/// An altitude in the reference the vehicle's firmware reads for NAV_TAKEOFF and DO_REPOSITION.
/// Only [`CommandAltitude::above_home`] picks the reference.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CommandAltitude(Reference);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Reference {
    AboveHome(f64),
    Amsl(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HomeUnknown;

impl CommandAltitude {
    /// Turns an altitude above home into the reference `firmware` reads. PX4 ignores the
    /// relative frame on these commands and reads z as AMSL (v1.17 SITL), so it needs home's
    /// AMSL altitude.
    pub fn above_home(
        firmware: Firmware,
        alt_m: f64,
        home_amsl_m: Option<f64>,
    ) -> Result<Self, HomeUnknown> {
        match firmware {
            Firmware::ArduPilot => Ok(Self(Reference::AboveHome(alt_m))),
            Firmware::Px4 => home_amsl_m
                .filter(|home| home.is_finite())
                .map(|home| Self(Reference::Amsl(home + alt_m)))
                .ok_or(HomeUnknown),
        }
    }

    #[allow(
        deprecated,
        reason = "frames 5 and 6 are the ones the old GCS verified in SITL"
    )]
    fn frame(self) -> MavFrame {
        match self.0 {
            Reference::AboveHome(_) => MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT_INT,
            Reference::Amsl(_) => MavFrame::MAV_FRAME_GLOBAL_INT,
        }
    }

    fn metres(self) -> f32 {
        match self.0 {
            Reference::AboveHome(alt) | Reference::Amsl(alt) => alt as f32,
        }
    }
}

/// The firmware does not take this command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsupported;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Yaw {
    /// Heading in degrees, 0..=360.
    Absolute(f32),
    /// Turn in degrees from the current heading. Negative turns counter-clockwise.
    Relative(f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotorTest {
    /// 1-based motor number.
    pub motor: u8,
    pub throttle_pct: f32,
    pub duration_s: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct CommandLong {
    command: MavCmd,
    params: [f32; 7],
}

#[derive(Debug, Clone, Copy)]
pub struct CommandInt {
    command: MavCmd,
    frame: MavFrame,
    params: [f32; 4],
    at: GlobalPoint,
    z: f32,
}

const NAN: f32 = f32::NAN;
const ALL_GIMBAL_DEVICES: f32 = 0.0;

fn custom_mode_flag() -> f32 {
    f32::from(MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED.bits())
}

/// What one MAV_CMD_PREFLIGHT_CALIBRATION calibrates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CalibrationSensor {
    Gyro,
    /// PX4's compass calibration. ArduPilot calibrates compasses with
    /// [`CommandLong::start_mag_cal`].
    Compass,
    /// Six-side accelerometer calibration.
    Accel,
    /// Board level, from one flat attitude.
    Level,
    /// ArduPilot's simple accelerometer calibration, from one flat attitude.
    SimpleAccel,
}

impl CommandLong {
    fn new(command: MavCmd, params: [f32; 7]) -> Self {
        Self { command, params }
    }

    pub fn arm() -> Self {
        Self::new(
            MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
    }

    pub fn disarm() -> Self {
        Self::new(MavCmd::MAV_CMD_COMPONENT_ARM_DISARM, [0.0; 7])
    }

    pub fn takeoff(alt: CommandAltitude) -> Self {
        let params = match alt.0 {
            // ArduPilot reads param5/6 = 0 as "here" and param7 as altitude above home.
            Reference::AboveHome(_) => [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, alt.metres()],
            // PX4 reads NaN yaw and position as "current".
            Reference::Amsl(_) => [0.0, 0.0, 0.0, NAN, NAN, NAN, alt.metres()],
        };
        Self::new(MavCmd::MAV_CMD_NAV_TAKEOFF, params)
    }

    pub fn land() -> Self {
        Self::new(MavCmd::MAV_CMD_NAV_LAND, [0.0; 7])
    }

    pub fn rtl() -> Self {
        Self::new(MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, [0.0; 7])
    }

    pub fn set_mode(mode: SettableMode) -> Self {
        let custom = mode.mode().custom_mode();
        let (main, sub) = match mode.layout {
            CustomModeLayout::Number => (custom as f32, 0.0),
            CustomModeLayout::Px4MainSub => (
                ((custom >> 16) & 0xFF) as f32,
                ((custom >> 24) & 0xFF) as f32,
            ),
        };
        Self::new(
            MavCmd::MAV_CMD_DO_SET_MODE,
            [custom_mode_flag(), main, sub, 0.0, 0.0, 0.0, 0.0],
        )
    }

    /// Ground speed in m/s. Throttle stays as is.
    pub fn change_speed(mps: f32) -> Self {
        Self::new(
            MavCmd::MAV_CMD_DO_CHANGE_SPEED,
            [1.0, mps, -1.0, 0.0, 0.0, 0.0, 0.0],
        )
    }

    /// PX4 starts from item 0 when `first_item` is 0, whatever the current item is. A resume
    /// passes the item it rewound to.
    pub fn mission_start(first_item: u16) -> Self {
        Self::new(
            MavCmd::MAV_CMD_MISSION_START,
            [f32::from(first_item), 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
    }

    pub fn set_mission_current(seq: u16) -> Self {
        Self::new(
            MavCmd::MAV_CMD_DO_SET_MISSION_CURRENT,
            [f32::from(seq), 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
    }

    /// CONDITION_YAW at the vehicle's default turn rate. PX4 does not act on it.
    pub fn condition_yaw(firmware: Firmware, yaw: Yaw) -> Result<Self, Unsupported> {
        if firmware == Firmware::Px4 {
            return Err(Unsupported);
        }
        let params = match yaw {
            Yaw::Absolute(deg) => [deg, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            Yaw::Relative(deg) => [
                deg.abs(),
                0.0,
                if deg < 0.0 { -1.0 } else { 1.0 },
                1.0,
                0.0,
                0.0,
                0.0,
            ],
        };
        Ok(Self::new(MavCmd::MAV_CMD_CONDITION_YAW, params))
    }

    /// Reboots the autopilot. Param 6 stays 0: the vehicle keeps its own refusal while armed.
    pub fn reboot_autopilot() -> Self {
        Self::new(
            MavCmd::MAV_CMD_PREFLIGHT_REBOOT_SHUTDOWN,
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
    }

    /// Starts one sensor calibration with MAV_CMD_PREFLIGHT_CALIBRATION.
    pub fn preflight_calibration(sensor: CalibrationSensor) -> Self {
        let mut params = [0.0; 7];
        match sensor {
            CalibrationSensor::Gyro => params[0] = 1.0,
            CalibrationSensor::Compass => params[1] = 1.0,
            CalibrationSensor::Accel => params[4] = 1.0,
            CalibrationSensor::Level => params[4] = 2.0,
            CalibrationSensor::SimpleAccel => params[4] = 4.0,
        }
        Self::new(MavCmd::MAV_CMD_PREFLIGHT_CALIBRATION, params)
    }

    /// Puts the vehicle in RC calibration: ArduPilot and PX4 ignore RC input until
    /// [`CommandLong::calibration_cancel`].
    pub fn rc_calibration() -> Self {
        Self::new(
            MavCmd::MAV_CMD_PREFLIGHT_CALIBRATION,
            [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0],
        )
    }

    /// The all-zero MAV_CMD_PREFLIGHT_CALIBRATION. PX4 cancels a running sensor calibration with
    /// it, and both firmwares leave RC calibration.
    pub fn calibration_cancel() -> Self {
        Self::new(MavCmd::MAV_CMD_PREFLIGHT_CALIBRATION, [0.0; 7])
    }

    /// ArduPilot's onboard compass calibration of every compass, saved when it succeeds.
    pub fn start_mag_cal() -> Self {
        Self::new(
            MavCmd::MAV_CMD_DO_START_MAG_CAL,
            [0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0],
        )
    }

    pub fn cancel_mag_cal() -> Self {
        Self::new(MavCmd::MAV_CMD_DO_CANCEL_MAG_CAL, [0.0; 7])
    }

    /// Asks for one message once. Harmless on every firmware, so it also probes a command path.
    pub fn request_message(message_id: u32) -> Self {
        Self::new(
            MavCmd::MAV_CMD_REQUEST_MESSAGE,
            [message_id as f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
    }

    /// Exactly one image.
    pub fn image_capture() -> Self {
        Self::new(
            MavCmd::MAV_CMD_IMAGE_START_CAPTURE,
            [0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0],
        )
    }

    /// Angles only, rates NaN. Roll and pitch hold the horizon, yaw is relative to the nose.
    pub fn gimbal_pitch_yaw(pitch_deg: f32, yaw_deg: f32) -> Self {
        let flags = GimbalManagerFlags::GIMBAL_MANAGER_FLAGS_ROLL_LOCK
            | GimbalManagerFlags::GIMBAL_MANAGER_FLAGS_PITCH_LOCK
            | GimbalManagerFlags::GIMBAL_MANAGER_FLAGS_YAW_IN_VEHICLE_FRAME;
        Self::new(
            MavCmd::MAV_CMD_DO_GIMBAL_MANAGER_PITCHYAW,
            [
                pitch_deg,
                yaw_deg,
                NAN,
                NAN,
                flags.bits() as f32,
                0.0,
                ALL_GIMBAL_DEVICES,
            ],
        )
    }

    pub fn roi_none() -> Self {
        Self::new(
            MavCmd::MAV_CMD_DO_SET_ROI_NONE,
            [ALL_GIMBAL_DEVICES, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
    }

    pub fn stop_tracking() -> Self {
        Self::new(MavCmd::MAV_CMD_CAMERA_STOP_TRACKING, [0.0; 7])
    }

    pub fn motor_test(firmware: Firmware, test: MotorTest) -> Self {
        let MotorTest {
            motor,
            throttle_pct,
            duration_s,
        } = test;
        match firmware {
            Firmware::ArduPilot => Self::new(
                MavCmd::MAV_CMD_DO_MOTOR_TEST,
                [
                    f32::from(motor),
                    0.0,
                    throttle_pct,
                    duration_s,
                    0.0,
                    0.0,
                    0.0,
                ],
            ),
            Firmware::Px4 => Self::new(
                MavCmd::MAV_CMD_ACTUATOR_TEST,
                [
                    throttle_pct / 100.0,
                    duration_s,
                    0.0,
                    0.0,
                    px4_actuator(motor),
                    0.0,
                    0.0,
                ],
            ),
        }
    }

    /// ArduPilot stops every motor with one command and ignores `motor`. PX4 stops one motor.
    pub fn motor_stop(firmware: Firmware, motor: u8) -> Self {
        match firmware {
            Firmware::ArduPilot => Self::new(
                MavCmd::MAV_CMD_DO_MOTOR_TEST,
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ),
            Firmware::Px4 => Self::new(
                MavCmd::MAV_CMD_ACTUATOR_TEST,
                [0.0, 0.0, 0.0, 0.0, px4_actuator(motor), 0.0, 0.0],
            ),
        }
    }

    pub fn command(&self) -> MavCmd {
        self.command
    }

    pub fn params(&self) -> [f32; 7] {
        self.params
    }

    pub fn to_message(&self, target: Target) -> MavMessage {
        let [param1, param2, param3, param4, param5, param6, param7] = self.params;
        MavMessage::COMMAND_LONG(COMMAND_LONG_DATA {
            param1,
            param2,
            param3,
            param4,
            param5,
            param6,
            param7,
            command: self.command,
            target_system: target.system,
            target_component: target.component,
            confirmation: 0,
        })
    }
}

/// PX4 ACTUATOR_TEST function N is motor N. Function 0 gets no ACK at all.
fn px4_actuator(motor: u8) -> f32 {
    f32::from(motor)
}

impl CommandInt {
    /// DO_REPOSITION at the vehicle's default speed, switching it to GUIDED as needed, keeping
    /// its heading.
    pub fn reposition(at: GlobalPoint, alt: CommandAltitude) -> Self {
        let change_mode =
            f32::from(MavDoRepositionFlags::MAV_DO_REPOSITION_FLAGS_CHANGE_MODE.bits());
        Self {
            command: MavCmd::MAV_CMD_DO_REPOSITION,
            frame: alt.frame(),
            params: [-1.0, change_mode, 0.0, NAN],
            at,
            z: alt.metres(),
        }
    }

    /// Points the gimbal at a location. Altitude above home, NaN when unknown; `sigma_m` is
    /// the altitude's uncertainty.
    #[allow(deprecated, reason = "frame 6 is the one the old GCS verified in SITL")]
    pub fn roi_location(at: GlobalPoint, alt_m: Option<f32>, sigma_m: Option<f32>) -> Self {
        Self {
            command: MavCmd::MAV_CMD_DO_SET_ROI_LOCATION,
            frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT_INT,
            params: [ALL_GIMBAL_DEVICES, sigma_m.unwrap_or(NAN), 0.0, 0.0],
            at,
            z: alt_m.unwrap_or(NAN),
        }
    }

    pub fn command(&self) -> MavCmd {
        self.command
    }

    pub fn frame(&self) -> MavFrame {
        self.frame
    }

    pub fn params(&self) -> [f32; 4] {
        self.params
    }

    pub fn at(&self) -> GlobalPoint {
        self.at
    }

    pub fn z(&self) -> f32 {
        self.z
    }

    pub fn to_message(&self, target: Target) -> MavMessage {
        let [param1, param2, param3, param4] = self.params;
        MavMessage::COMMAND_INT(COMMAND_INT_DATA {
            param1,
            param2,
            param3,
            param4,
            x: self.at.lat_e7,
            y: self.at.lon_e7,
            z: self.z,
            command: self.command,
            target_system: target.system,
            target_component: target.component,
            frame: self.frame,
            current: 0,
            autocontinue: 0,
        })
    }
}

/// One command as it goes on the wire, in whichever message carries it.
#[derive(Debug, Clone, Copy)]
pub enum MavCommand {
    Long(CommandLong),
    Int(CommandInt),
}

/// A command's bytes, compared bit for bit: two commands with equal wires say the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Wire {
    command: u32,
    frame: Option<u8>,
    params: [u32; 7],
}

impl MavCommand {
    pub fn command(&self) -> MavCmd {
        match self {
            Self::Long(long) => long.command,
            Self::Int(int) => int.command,
        }
    }

    pub fn to_message(&self, target: Target) -> MavMessage {
        match self {
            Self::Long(long) => long.to_message(target),
            Self::Int(int) => int.to_message(target),
        }
    }

    pub fn wire(&self) -> Wire {
        match self {
            Self::Long(long) => Wire {
                command: long.command as u32,
                frame: None,
                params: long.params.map(f32::to_bits),
            },
            Self::Int(int) => {
                let [p1, p2, p3, p4] = int.params.map(f32::to_bits);
                Wire {
                    command: int.command as u32,
                    frame: Some(int.frame as u8),
                    params: [
                        p1,
                        p2,
                        p3,
                        p4,
                        int.at.lat_e7 as u32,
                        int.at.lon_e7 as u32,
                        int.z.to_bits(),
                    ],
                }
            }
        }
    }
}

impl Wire {
    pub fn command(&self) -> u32 {
        self.command
    }
}

impl From<CommandLong> for MavCommand {
    fn from(command: CommandLong) -> Self {
        Self::Long(command)
    }
}

impl From<CommandInt> for MavCommand {
    fn from(command: CommandInt) -> Self {
        Self::Int(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: Target = Target {
        system: 7,
        component: 1,
    };

    #[test]
    fn command_int_message_carries_point_altitude_and_target() {
        let at = GlobalPoint::from_degrees(37.4012345, 127.1098765).unwrap();
        let alt = CommandAltitude::above_home(Firmware::Px4, 30.0, Some(38.25)).unwrap();
        let MavMessage::COMMAND_INT(data) = CommandInt::reposition(at, alt).to_message(TARGET)
        else {
            panic!("reposition is a COMMAND_INT");
        };
        assert_eq!(
            (data.x, data.y, data.z),
            (374_012_345, 1_271_098_765, 68.25)
        );
        assert_eq!((data.target_system, data.target_component), (7, 1));
        assert_eq!(data.command, MavCmd::MAV_CMD_DO_REPOSITION);
    }

    #[test]
    fn command_long_message_carries_params_and_target() {
        let MavMessage::COMMAND_LONG(data) = CommandLong::arm().to_message(TARGET) else {
            panic!("arm is a COMMAND_LONG");
        };
        assert_eq!(data.command, MavCmd::MAV_CMD_COMPONENT_ARM_DISARM);
        assert_eq!(
            (data.param1, data.target_system, data.confirmation),
            (1.0, 7, 0)
        );
    }

    #[test]
    fn px4_altitude_needs_home() {
        assert_eq!(
            CommandAltitude::above_home(Firmware::Px4, 10.0, None),
            Err(HomeUnknown)
        );
        assert_eq!(
            CommandAltitude::above_home(Firmware::Px4, 10.0, Some(f64::NAN)),
            Err(HomeUnknown)
        );
        assert!(CommandAltitude::above_home(Firmware::ArduPilot, 10.0, None).is_ok());
    }

    #[test]
    fn points_outside_the_globe_are_refused() {
        assert!(GlobalPoint::from_degrees(90.5, 0.0).is_none());
        assert!(GlobalPoint::from_degrees(0.0, -180.5).is_none());
        assert!(GlobalPoint::from_degrees(f64::NAN, 0.0).is_none());
    }
}
