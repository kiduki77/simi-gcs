//! `POST /vehicles/{sysid}/commands` (spec OPS-06). The body is one [`CommandBody`], told apart
//! by `verb`. Any field the verb does not have is refused with 400, `source` included, because
//! only the server says where a command came from (spec A-22). A value out of its range is 400
//! `invalid_param` naming the field. Takeoff, goto and change_altitude above the altitude limit
//! need `altitude_permit`, an approval number the audit row keeps (spec C-9). The answer is a
//! [`CommandAccepted`] only when the vehicle accepted the command; every other result is an error
//! code, ambiguity included.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::{
    FieldGroup, LinkUnavailable, OnboardItem, ParamFault, Permit, QueuedBy, RejectReason,
    SendError, Sysid, UnverifiedCause, VehicleResult,
};
use serde::{Deserialize, Serialize};
use simi_http::{
    ApiError, AssistantClass, Audit, AuditCloser, AuditOutcome, Auth, DomainError, EventKind,
    Params, Role, RouteSpec, Routes,
};
use simi_mavlink::Mode;
use utoipa::ToSchema;

use crate::command::issue::{
    AckGap, AfterItem, CommandOutcome, CommandSource, Commander, Confirmation, IssueError, Issued,
    MissionItemFault, StartStage,
};
use crate::command::types::{
    AltM, Command, GimbalPitch, GimbalYaw, HeadingDeg, ItemNo, Lat, Lon, ModeName, MotorNo, Mps,
    TestSecs, ThrottlePct, TurnDeg, YawTarget,
};
use crate::command::validate::Ceiling;
use crate::fence::http::FenceBlockName;
use crate::http::{Position, UnverifiedKind};

/// One operator command. Ranges are checked on arrival.
#[derive(Debug, Clone, PartialEq, Deserialize, ToSchema)]
#[serde(tag = "verb", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandBody {
    Arm {},
    /// Refused in the air (spec A-1).
    Disarm {},
    Takeoff {
        /// Metres above home.
        #[schema(exclusive_minimum = 0.0, maximum = 10_000.0)]
        alt_m: f64,
        /// Passes the altitude limit.
        #[serde(default)]
        altitude_permit: Option<CommandPermit>,
    },
    Land {},
    Rtl {},
    SetMode {
        mode: String,
    },
    ChangeSpeed {
        /// Ground speed in metres per second.
        #[schema(exclusive_minimum = 0.0, maximum = 100.0)]
        mps: f64,
    },
    Pause {},
    Continue {},
    MissionStart {
        /// The item to start at, as MISSION_CURRENT numbers it. ArduPilot counts from 1 and takes
        /// 0 as its first item too. PX4 counts from 0. ArduPilot takes only its first item (0, 1).
        #[serde(default)]
        first_item: u16,
    },
    SetCurrent {
        item: u16,
    },
    Goto {
        #[schema(minimum = -90.0, maximum = 90.0)]
        lat: f64,
        #[schema(minimum = -180.0, maximum = 180.0)]
        lon: f64,
        /// Metres above home.
        #[schema(exclusive_minimum = 0.0, maximum = 10_000.0)]
        alt_m: f64,
        /// Passes the altitude limit.
        #[serde(default)]
        altitude_permit: Option<CommandPermit>,
    },
    LandHere {
        #[schema(minimum = -90.0, maximum = 90.0)]
        lat: f64,
        #[schema(minimum = -180.0, maximum = 180.0)]
        lon: f64,
    },
    ChangeAltitude {
        /// Metres above home.
        #[schema(exclusive_minimum = 0.0, maximum = 10_000.0)]
        alt_m: f64,
        /// Passes the altitude limit.
        #[serde(default)]
        altitude_permit: Option<CommandPermit>,
    },
    SetYaw {
        /// A heading 0 to 360, or with `relative` a turn -360 to 360, positive clockwise.
        #[schema(minimum = -360.0, maximum = 360.0)]
        heading_deg: f64,
        #[serde(default)]
        relative: bool,
    },
    HoldYaw {},
    Capture {},
    Gimbal {
        /// Positive up.
        #[schema(minimum = -90.0, maximum = 90.0)]
        pitch_deg: f64,
        /// From the nose, positive right.
        #[schema(minimum = -180.0, maximum = 180.0)]
        yaw_deg: f64,
    },
    PointGimbalAt {
        #[schema(minimum = -90.0, maximum = 90.0)]
        lat: f64,
        #[schema(minimum = -180.0, maximum = 180.0)]
        lon: f64,
    },
    PointGimbalClear {},
    StopTracking {},
    MotorTest {
        #[schema(minimum = 1)]
        motor: u8,
        #[schema(exclusive_minimum = 0.0, maximum = 30.0)]
        throttle_pct: f64,
        #[schema(exclusive_minimum = 0.0, maximum = 3.0)]
        duration_s: f64,
    },
    MotorStop {
        /// Required on PX4, ignored on ArduPilot.
        #[schema(minimum = 1)]
        motor: Option<u8>,
    },
}

/// A flight approval number that passes the altitude limit (spec C-9). Any operator may enter
/// one; the command's audit row keeps it.
#[derive(Debug, Clone, PartialEq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandPermit {
    /// 1 to 64 characters after trimming, no control or format characters.
    pub number: String,
    /// At most 500 characters after trimming. Blank is none.
    #[serde(default)]
    pub note: Option<String>,
}

impl CommandPermit {
    fn permit(self) -> Result<Permit, CommandError> {
        Permit::new(&self.number, self.note.as_deref()).map_err(|error| {
            CommandError::InvalidParam(match error.field {
                "number" => "altitude_permit.number",
                _ => "altitude_permit.note",
            })
        })
    }
}

impl CommandBody {
    /// The command, or the first field out of its range.
    pub fn command(self) -> Result<Command, CommandError> {
        fn field<T, E>(name: &'static str, value: Result<T, E>) -> Result<T, CommandError> {
            value.map_err(|_| CommandError::InvalidParam(name))
        }
        fn permit(permit: Option<CommandPermit>) -> Result<Option<Permit>, CommandError> {
            permit.map(CommandPermit::permit).transpose()
        }
        Ok(match self {
            Self::Arm {} => Command::Arm,
            Self::Disarm {} => Command::Disarm,
            Self::Takeoff {
                alt_m,
                altitude_permit,
            } => Command::Takeoff {
                alt_m: field("alt_m", AltM::new(alt_m))?,
                permit: permit(altitude_permit)?,
            },
            Self::Land {} => Command::Land,
            Self::Rtl {} => Command::Rtl,
            Self::SetMode { mode } => Command::SetMode {
                mode: field("mode", ModeName::new(&mode))?,
            },
            Self::ChangeSpeed { mps } => Command::ChangeSpeed {
                mps: field("mps", Mps::new(mps))?,
            },
            Self::Pause {} => Command::Pause,
            Self::Continue {} => Command::Continue,
            Self::MissionStart { first_item } => Command::MissionStart {
                first_item: ItemNo(first_item),
            },
            Self::SetCurrent { item } => Command::SetCurrent { item: ItemNo(item) },
            Self::Goto {
                lat,
                lon,
                alt_m,
                altitude_permit,
            } => Command::Goto {
                lat: field("lat", Lat::new(lat))?,
                lon: field("lon", Lon::new(lon))?,
                alt_m: field("alt_m", AltM::new(alt_m))?,
                permit: permit(altitude_permit)?,
            },
            Self::LandHere { lat, lon } => Command::LandHere {
                lat: field("lat", Lat::new(lat))?,
                lon: field("lon", Lon::new(lon))?,
            },
            Self::ChangeAltitude {
                alt_m,
                altitude_permit,
            } => Command::ChangeAltitude {
                alt_m: field("alt_m", AltM::new(alt_m))?,
                permit: permit(altitude_permit)?,
            },
            Self::SetYaw {
                heading_deg,
                relative,
            } => Command::SetYaw {
                target: if relative {
                    YawTarget::Relative(field("heading_deg", TurnDeg::new(heading_deg))?)
                } else {
                    YawTarget::Absolute(field("heading_deg", HeadingDeg::new(heading_deg))?)
                },
            },
            Self::HoldYaw {} => Command::HoldYaw,
            Self::Capture {} => Command::Capture,
            Self::Gimbal { pitch_deg, yaw_deg } => Command::Gimbal {
                pitch: field("pitch_deg", GimbalPitch::new(pitch_deg))?,
                yaw: field("yaw_deg", GimbalYaw::new(yaw_deg))?,
            },
            Self::PointGimbalAt { lat, lon } => Command::PointGimbalAt {
                lat: field("lat", Lat::new(lat))?,
                lon: field("lon", Lon::new(lon))?,
            },
            Self::PointGimbalClear {} => Command::PointGimbalClear,
            Self::StopTracking {} => Command::StopTracking,
            Self::MotorTest {
                motor,
                throttle_pct,
                duration_s,
            } => Command::MotorTest {
                motor: field("motor", MotorNo::new(motor))?,
                throttle_pct: field("throttle_pct", ThrottlePct::new(throttle_pct))?,
                duration: field("duration_s", TestSecs::new(duration_s))?,
            },
            Self::MotorStop { motor } => Command::MotorStop {
                motor: motor
                    .map(|motor| field("motor", MotorNo::new(motor)))
                    .transpose()?,
            },
        })
    }
}

/// The vehicle accepted the command.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct CommandAccepted {
    pub confirmed_by: ConfirmedBy,
    /// Set when a fence pulled the target in; the vehicle was sent `applied`.
    pub adjusted: Option<Adjustment>,
    /// An ArduPilot arm paused the companion's flight log download first.
    pub log_download_paused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmedBy {
    /// The vehicle's ACK for this command.
    Ack,
    /// No ACK came, or it could have been another command's, and the vehicle's telemetry after
    /// the send showed the mode or armed state the command asked for, changed from before it.
    Telemetry,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Adjustment {
    pub requested: Position,
    pub applied: Position,
    pub fence: String,
}

impl From<CommandOutcome> for CommandAccepted {
    fn from(outcome: CommandOutcome) -> Self {
        Self {
            confirmed_by: match outcome.confirmed_by {
                Confirmation::Ack => ConfirmedBy::Ack,
                Confirmation::Telemetry { .. } => ConfirmedBy::Telemetry,
            },
            adjusted: outcome.adjusted.map(|clamp| Adjustment {
                requested: Position::from(clamp.requested),
                applied: Position::from(clamp.applied),
                fence: clamp.fence.as_str().to_owned(),
            }),
            log_download_paused: outcome.log_download_paused,
        }
    }
}

/// Every way a command request ends without the vehicle's accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    /// Not JSON, an unknown verb, a missing field, or a field the verb does not have.
    InvalidCommand,
    /// The named field is outside its range.
    InvalidParam(&'static str),
    Issue(IssueError),
}

impl From<IssueError> for CommandError {
    fn from(error: IssueError) -> Self {
        Self::Issue(error)
    }
}

fn field_name(field: FieldGroup) -> &'static str {
    match field {
        FieldGroup::Armed => "armed",
        FieldGroup::Position => "position",
        FieldGroup::Heading => "heading",
        FieldGroup::Mode => "mode",
    }
}

/// The error code and params of a validation refusal, for an issue error and for availability.
pub(crate) fn reject(reason: &RejectReason) -> (&'static str, Params) {
    let mut params = Params::new();
    match reason {
        RejectReason::Unknown(field) | RejectReason::Stale(field) => {
            params.insert("field".to_owned(), field_name(*field).into());
        }
        RejectReason::GeofenceBlocked { fence, why } => {
            params.insert("fence".to_owned(), fence.as_str().into());
            let why = serde_json::to_value(FenceBlockName::from(*why)).expect("an enum serializes");
            params.insert("why".to_owned(), why);
        }
        RejectReason::InvalidParam(ParamFault::MotorRequired) => {
            params.insert("field".to_owned(), "motor".into());
        }
        RejectReason::InvalidParam(ParamFault::FirstItemUnsupported) => {
            params.insert("field".to_owned(), "first_item".into());
        }
        RejectReason::InMissionMode { mode } => {
            params.insert("mode".to_owned(), mode.name().into());
        }
        RejectReason::VehicleUnsupported { mav_type } => {
            params.insert("mav_type".to_owned(), (*mav_type).into());
        }
        RejectReason::PadOrderHeld {
            waiting_for: Some(peer),
        } => {
            params.insert("waiting_for".to_owned(), peer.get().into());
        }
        RejectReason::AltitudeAboveLimit { limit_m } => {
            params.insert("limit_m".to_owned(), limit_m.get().into());
        }
        RejectReason::SafetyUnverified(cause) => {
            let kind = serde_json::to_value(UnverifiedKind::from(cause.kind()))
                .expect("an enum serializes");
            params.insert("cause".to_owned(), kind);
            match cause {
                UnverifiedCause::Differs { name }
                | UnverifiedCause::Unreadable { name: Some(name) } => {
                    params.insert("name".to_owned(), name.as_str().into());
                }
                UnverifiedCause::OnboardDiffers { item }
                | UnverifiedCause::OnboardUnreadable { item } => {
                    let item = match item {
                        OnboardItem::Fence => "fence",
                        OnboardItem::Rally => "rally",
                    };
                    params.insert("item".to_owned(), item.into());
                }
                _ => {}
            }
        }
        _ => {}
    }
    (reject_code(reason), params)
}

fn reject_code(reason: &RejectReason) -> &'static str {
    match reason {
        RejectReason::Airborne => "airborne",
        RejectReason::NotAirborne => "not_airborne",
        RejectReason::AlreadyArmed => "already_armed",
        RejectReason::AlreadyDisarmed => "already_disarmed",
        RejectReason::Disarmed => "disarmed",
        RejectReason::ArmedForMotorTest => "armed_for_motor_test",
        RejectReason::Unknown(_) => "observation_unknown",
        RejectReason::Stale(_) => "observation_stale",
        RejectReason::IdentityUnverified => "identity_unverified",
        RejectReason::ProfileUnresolved => "profile_unresolved",
        RejectReason::VehicleUnsupported { .. } => "vehicle_unsupported",
        RejectReason::FirmwareUnsupported => "unsupported_firmware",
        RejectReason::HomeUnknown => "home_unknown",
        RejectReason::ModeNotGuided => "mode_not_guided",
        RejectReason::GeofenceBlocked { .. } => "geofence_blocked",
        RejectReason::GeofenceUnknown => "geofence_unknown",
        RejectReason::PadOrderHeld { .. } => "pad_order_held",
        RejectReason::NoTrackingComponent => "no_tracking_component",
        RejectReason::PointingUnavailable => "pointing_unavailable",
        RejectReason::InvalidParam(ParamFault::UnknownMode) => "unknown_mode",
        RejectReason::InvalidParam(ParamFault::MotorRequired) => "invalid_param",
        RejectReason::SafetyUnverified(_) => "safety_unverified",
        RejectReason::AltitudeAboveLimit { .. } => "altitude_above_limit",
        RejectReason::AltitudeLimitUnknown => "altitude_limit_unknown",
        RejectReason::InvalidParam(ParamFault::FirstItemUnsupported) => "invalid_param",
        RejectReason::InMissionMode { .. } => "vehicle_in_mission_mode",
    }
}

fn vehicle_result(result: VehicleResult) -> &'static str {
    match result {
        VehicleResult::TemporarilyRejected => "temporarily_rejected",
        VehicleResult::Denied => "denied",
        VehicleResult::Unsupported => "unsupported",
        VehicleResult::Failed => "failed",
        VehicleResult::Cancelled => "cancelled",
    }
}

/// Who queued the command already in flight (spec A-17).
fn queued_by(by: QueuedBy) -> &'static str {
    match by {
        QueuedBy::Operator => "operator",
        QueuedBy::PadOrder => "pad_order",
        QueuedBy::LandHere => "land_here",
    }
}

/// What a two-frame start's error would be had no frame gone out before it.
fn alone(cause: &AfterItem) -> CommandError {
    CommandError::Issue(match cause {
        AfterItem::Send(error) => IssueError::Send(*error),
        AfterItem::Rejected(reason) => IssueError::Rejected(reason.clone()),
        AfterItem::Overtaken => IssueError::Overtaken,
        AfterItem::UnknownVehicle => IssueError::UnknownVehicle,
    })
}

fn stage_name(stage: StartStage) -> &'static str {
    match stage {
        StartStage::SetCurrent => "set_current",
        StartStage::Start => "start",
    }
}

/// The error code the link's result alone would have given.
fn ack_gap(gap: AckGap) -> &'static str {
    match gap {
        AckGap::NoAck => "ack_timeout",
        AckGap::Ambiguous => "ack_ambiguous",
    }
}

impl DomainError for CommandError {
    fn code(&self) -> &'static str {
        match self {
            Self::InvalidCommand => "invalid_command",
            Self::InvalidParam(_) => "invalid_param",
            Self::Issue(IssueError::UnknownVehicle) => "unknown_vehicle",
            Self::Issue(IssueError::Rejected(reason)) => reject_code(reason),
            Self::Issue(IssueError::Overtaken) => "overtaken",
            Self::Issue(IssueError::SequencerReleased) => "sequencer_released",
            Self::Issue(IssueError::Send(error)) => match error {
                SendError::LinkUnavailable(LinkUnavailable::NoRoute) => "link_down",
                SendError::LinkUnavailable(LinkUnavailable::IdentityConflict) => {
                    "vehicle_identity_conflict"
                }
                SendError::LinkUnavailable(LinkUnavailable::IdentityRestricted) => {
                    "vehicle_identity_restricted"
                }
                SendError::LinkUnavailable(LinkUnavailable::SigningPending) => {
                    "link_signing_pending"
                }
                SendError::LinkUnavailable(LinkUnavailable::Congested) => "link_congested",
                SendError::RequestInFlight { .. } => "request_in_flight",
                SendError::NoAck => "ack_timeout",
                SendError::VehicleRejected(_) => "vehicle_rejected",
                SendError::Superseded => "superseded",
                SendError::AckAmbiguous => "ack_ambiguous",
            },
            Self::Issue(IssueError::OtherMode { .. }) => "vehicle_in_other_mode",
            Self::Issue(IssueError::Repeat) => "request_in_flight",
            Self::Issue(IssueError::Busy) => "vehicle_busy",
            Self::Issue(IssueError::PartlySent { cause, .. }) => alone(cause).code(),
            Self::Issue(IssueError::MissionItem(MissionItemFault::Restarted { .. })) => {
                "mission_restarted"
            }
            Self::Issue(IssueError::MissionItem(MissionItemFault::Unconfirmed { .. })) => {
                "mission_item_unconfirmed"
            }
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::InvalidCommand | Self::InvalidParam(_) => StatusCode::BAD_REQUEST,
            Self::Issue(IssueError::UnknownVehicle) => StatusCode::NOT_FOUND,
            Self::Issue(IssueError::Rejected(RejectReason::InvalidParam(_))) => {
                StatusCode::BAD_REQUEST
            }
            Self::Issue(
                IssueError::Rejected(_)
                | IssueError::Overtaken
                | IssueError::SequencerReleased
                | IssueError::Repeat,
            ) => StatusCode::CONFLICT,
            Self::Issue(IssueError::Busy) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Issue(IssueError::Send(error)) => match error {
                SendError::LinkUnavailable(
                    LinkUnavailable::NoRoute | LinkUnavailable::Congested,
                ) => StatusCode::SERVICE_UNAVAILABLE,
                SendError::LinkUnavailable(_)
                | SendError::RequestInFlight { .. }
                | SendError::VehicleRejected(_)
                | SendError::Superseded => StatusCode::CONFLICT,
                // Sent, and the vehicle may or may not have acted.
                SendError::NoAck | SendError::AckAmbiguous => StatusCode::GATEWAY_TIMEOUT,
            },
            // Sent and taken, and the vehicle may fly an item other than the one it stopped at.
            Self::Issue(IssueError::OtherMode { .. } | IssueError::MissionItem(_)) => {
                StatusCode::GATEWAY_TIMEOUT
            }
            Self::Issue(IssueError::PartlySent { cause, .. }) => alone(cause).status(),
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            Self::InvalidParam(field) => {
                params.insert("field".to_owned(), (*field).into());
            }
            Self::Issue(IssueError::Rejected(reason)) => return reject(reason).1,
            Self::Issue(IssueError::Send(SendError::VehicleRejected(result))) => {
                params.insert("result".to_owned(), vehicle_result(*result).into());
            }
            Self::Issue(IssueError::Repeat) => {
                params.insert("source".to_owned(), queued_by(QueuedBy::Operator).into());
            }
            Self::Issue(IssueError::Send(SendError::RequestInFlight { by: Some(by) })) => {
                params.insert("source".to_owned(), queued_by(*by).into());
            }
            Self::Issue(IssueError::PartlySent { stage, cause }) => {
                let mut params = alone(cause).params();
                params.insert("stage".to_owned(), stage_name(*stage).into());
                return params;
            }
            Self::Issue(IssueError::OtherMode { ack, mode }) => {
                params.insert("ack".to_owned(), ack_gap(*ack).into());
                params.insert("mode".to_owned(), mode.name().into());
                if let Mode::Unknown { custom_mode } = mode {
                    params.insert("custom_mode".to_owned(), (*custom_mode).into());
                }
            }
            Self::Issue(IssueError::MissionItem(fault)) => match fault {
                MissionItemFault::Restarted { expected, shown } => {
                    params.insert("expected_item".to_owned(), (*expected).into());
                    params.insert("item".to_owned(), (*shown).into());
                }
                MissionItemFault::Unconfirmed { expected } => {
                    params.insert("expected_item".to_owned(), (*expected).into());
                }
            },
            _ => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "dispatch_condition_yaw_firmware_gate_unsupported_firmware",
            "dispatch_encode_change_altitude_position_unknown",
            "dispatch_encode_hold_unsupported_firmware",
            "dispatch_encode_hold_yaw_heading_unknown",
            "dispatch_encode_mode_change_unsupported_firmware",
            "dispatch_encode_motor_stop_unsupported_firmware",
            "dispatch_encode_motor_test_unsupported_firmware",
            "dispatch_home_relative_frame_home_unknown",
            "errors_command_ack_timeout",
            "errors_command_geofence_blocked",
            "errors_command_geofence_unknown",
            "errors_command_invalid_param",
            "errors_command_link_down",
            "errors_command_link_signing_pending",
            "errors_command_missing_param",
            "errors_command_precondition_failed",
            "errors_command_rejected",
            "errors_command_request_in_flight",
            "errors_command_send_failed",
            "errors_command_target_intel_unavailable",
            "errors_command_unknown_mode",
            "errors_command_unknown_vehicle",
            "errors_command_unsupported_verb",
            "errors_command_vehicle_identity_conflict",
            "vehicle_mission_profile_resolve_profile_profile_unsupported_vehicle",
        ]
    }
}

impl IntoResponse for CommandError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

/// `POST /vehicles/{sysid}/commands`, for `/api/ops/v1`.
pub fn routes(commander: Commander) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(issue_command),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::Audited(EventKind::flight_command("ops.vehicle.command")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(commander)
}

/// Sends one command and answers once the vehicle did: its ACK, or for a mode change, arm, disarm
/// or PX4 takeoff whose ACK was lost or ambiguous, its telemetry. Any other end is an error,
/// including `ack_timeout`, `ack_ambiguous`, `vehicle_in_other_mode` and `superseded`, where the
/// vehicle may or may not have acted. The audit row records which it was. Any request to the
/// vehicle, even one that does not parse, first ends its land_here wait (spec A-5). A flight
/// request, or one that does not parse, also stops the copies of earlier commands unless it repeats
/// the same command, and cancels a request still waiting to go out (A-19, A-23). The same request
/// again while the first still waits to go out answers `request_in_flight` at once. Every
/// `request_in_flight` names who queued the command in flight in `params.source`: `operator`,
/// `pad_order` or `land_here` (A-17). With 16 requests already waiting for the vehicle's turn,
/// when a gimbal request cannot take the map pointing back in time, or when a transfer holds the
/// vehicle's mission slot (a PX4 mission_start), the answer is `vehicle_busy` and nothing is sent;
/// return, land, mode change, pause, continue and speed change are never refused so (A-26). A
/// request whose client goes away still runs to its end, and its audit row records that end. A
/// mission_start goes only while a fresh mode shows the vehicle flying no mission
/// (`vehicle_in_mission_mode`, `observation_stale`, `observation_unknown`). On PX4 it also needs
/// the autopilot's HEARTBEAT to show the vehicle armed now (`disarmed`, `observation_stale` or
/// `observation_unknown` with `params.field` `armed`), because PX4 arms on MISSION_START; send it
/// after `arm` answered. It is two steps. ArduPilot sends DO_SET_MISSION_CURRENT, then
/// MISSION_START. PX4 sends MISSION_SET_CURRENT, waits up to 3 s for MISSION_CURRENT to show the
/// item, then enters the MISSION mode, which does not arm. An error after the first step may have
/// reached the vehicle carries `params.stage` (`set_current`, `start`); without `stage` nothing
/// went out (A-11). An ArduPilot continue, or a mode change into its mission mode, of a vehicle not
/// seen disarmed then waits up to 3 s for MISSION_CURRENT to show the mission running. An item
/// before the one it showed at the send answers `mission_restarted` (`params.expected_item`,
/// `params.item`). No running report, or no fresh item at the send, answers
/// `mission_item_unconfirmed` (`params.expected_item`, null when unknown). Both mean the vehicle
/// took the command (A-11).
#[utoipa::path(
    post,
    path = "/vehicles/{sysid}/commands",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = CommandBody,
    responses((status = 200, body = CommandAccepted))
)]
async fn issue_command(
    State(commander): State<Commander>,
    Path(sysid): Path<u8>,
    closer: AuditCloser,
    body: Bytes,
) -> Result<Json<CommandAccepted>, CommandError> {
    let request = tokio::spawn(async move {
        let (result, altitude) = issue_body(&commander, sysid, &body).await;
        let status = result
            .as_ref()
            .map_or_else(DomainError::status, |_| StatusCode::OK);
        closer.close(status, Some(audit_outcome(&result, altitude)));
        result
    });
    match request.await {
        Ok(result) => result.map(|outcome| Json(CommandAccepted::from(outcome))),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        // Cancelled with the runtime, which drops this handler too.
        Err(_) => std::future::pending().await,
    }
}

/// The request's end, and what its audit row keeps about the altitude limit.
async fn issue_body(
    commander: &Commander,
    sysid: u8,
    body: &[u8],
) -> (Result<CommandOutcome, CommandError>, Params) {
    let Some(sysid) = Sysid::new(sysid) else {
        return (Err(IssueError::UnknownVehicle.into()), Params::new());
    };
    let command = match parse(body) {
        Ok(command) => command,
        Err(error) => {
            commander.interrupt(sysid).await;
            return (Err(error), Params::new());
        }
    };
    let Issued { result, ceiling } = commander
        .issue_judged(sysid, command.clone(), CommandSource::Operator)
        .await;
    (
        result.map_err(CommandError::from),
        altitude_audit(sysid, &command, ceiling),
    )
}

/// Spec C-9. The approval number an altitude command carries, with the vehicle and the altitude
/// it passed, and the limit the command was judged by: `null` when it could not be read, absent
/// when the command never reached validation.
fn altitude_audit(sysid: Sysid, command: &Command, ceiling: Ceiling) -> Params {
    let mut audited = Params::new();
    let Some((alt_m, permit)) = command.altitude() else {
        return audited;
    };
    if let Some(permit) = permit {
        audited.insert("sysid".to_owned(), sysid.get().into());
        audited.insert("alt_m".to_owned(), alt_m.get().into());
        audited.insert(
            "altitude_permit".to_owned(),
            serde_json::json!({"number": permit.number(), "note": permit.note()}),
        );
    }
    match ceiling {
        Ceiling::Known(limit) => {
            audited.insert("limit_m".to_owned(), limit.get().into());
        }
        Ceiling::Unreadable => {
            audited.insert("limit_m".to_owned(), serde_json::Value::Null);
        }
        Ceiling::NotRead => {}
    }
    audited
}

/// What the audit row adds to the request: how the vehicle confirmed the command, or the error
/// code and params it ended with, and `altitude`.
fn audit_outcome(result: &Result<CommandOutcome, CommandError>, altitude: Params) -> AuditOutcome {
    let mut audited = altitude;
    match result {
        Ok(CommandOutcome { confirmed_by, .. }) => {
            let (by, ack) = match confirmed_by {
                Confirmation::Ack => ("ack", None),
                Confirmation::Telemetry { ack } => ("telemetry", Some(ack_gap(*ack))),
            };
            audited.insert("confirmed_by".to_owned(), by.into());
            if let Some(ack) = ack {
                audited.insert("ack".to_owned(), ack.into());
            }
        }
        Err(error) => {
            audited.insert("code".to_owned(), error.code().into());
            let params = error.params();
            if !params.is_empty() {
                audited.insert("params".to_owned(), serde_json::Value::Object(params));
            }
        }
    }
    AuditOutcome(audited)
}

/// serde also reads a tagged enum from an array such as `["arm"]`; only an object is a command.
fn parse(body: &[u8]) -> Result<Command, CommandError> {
    if body.trim_ascii_start().first() != Some(&b'{') {
        return Err(CommandError::InvalidCommand);
    }
    serde_json::from_slice::<CommandBody>(body)
        .map_err(|_| CommandError::InvalidCommand)?
        .command()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::types::OutOfRange;

    fn parse(json: &str) -> Result<Command, CommandError> {
        super::parse(json.as_bytes())
    }

    #[test]
    fn a_body_names_its_verb_and_only_that_verbs_fields() {
        assert_eq!(parse(r#"{"verb":"arm"}"#), Ok(Command::Arm));
        assert_eq!(
            parse(r#"{"verb":"mission_start"}"#),
            Ok(Command::MissionStart {
                first_item: ItemNo(0)
            })
        );
        assert_eq!(
            parse(r#"{"verb":"goto","lat":1,"lon":2}"#),
            Err(CommandError::InvalidCommand),
            "missing alt_m"
        );
        assert_eq!(
            parse(r#"{"verb":"fly_away"}"#),
            Err(CommandError::InvalidCommand)
        );
        assert_eq!(parse("not json"), Err(CommandError::InvalidCommand));
        assert_eq!(parse(r#" {"verb":"arm"}"#), Ok(Command::Arm));
        for array in [r#"["arm"]"#, r#"["takeoff", 10]"#, r#" ["rtl"]"#] {
            assert_eq!(parse(array), Err(CommandError::InvalidCommand), "{array}");
        }
    }

    /// A value MAVLink would carry as f32 inf or 0 is refused, not sent.
    #[test]
    fn altitude_and_speed_have_an_upper_bound() {
        for body in [
            r#"{"verb":"takeoff","alt_m":1e39}"#,
            r#"{"verb":"takeoff","alt_m":1e-50}"#,
            r#"{"verb":"takeoff","alt_m":10000.001}"#,
            r#"{"verb":"change_altitude","alt_m":1e39}"#,
            r#"{"verb":"goto","lat":1,"lon":2,"alt_m":1e39}"#,
        ] {
            let error = parse(body).unwrap_err();
            assert_eq!(error, CommandError::InvalidParam("alt_m"), "{body}");
            assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        }
        for body in [
            r#"{"verb":"change_speed","mps":1e39}"#,
            r#"{"verb":"change_speed","mps":1e-50}"#,
            r#"{"verb":"change_speed","mps":100.001}"#,
        ] {
            assert_eq!(
                parse(body),
                Err(CommandError::InvalidParam("mps")),
                "{body}"
            );
        }
        assert!(parse(r#"{"verb":"takeoff","alt_m":10000}"#).is_ok());
        assert!(parse(r#"{"verb":"change_speed","mps":100}"#).is_ok());
        assert_eq!(AltM::new(1e39), Err(OutOfRange("AltM")));
    }

    #[test]
    fn a_telemetry_confirmation_says_so() {
        let accepted = CommandAccepted::from(CommandOutcome {
            confirmed_by: Confirmation::Telemetry { ack: AckGap::NoAck },
            adjusted: None,
            log_download_paused: false,
        });
        assert_eq!(
            serde_json::to_value(accepted).unwrap(),
            serde_json::json!({
                "confirmed_by": "telemetry",
                "adjusted": null,
                "log_download_paused": false,
            })
        );
    }

    #[test]
    fn a_vehicle_refusal_is_a_conflict_naming_the_result() {
        let error = CommandError::Issue(IssueError::Send(SendError::VehicleRejected(
            VehicleResult::Denied,
        )));
        assert_eq!(error.status(), StatusCode::CONFLICT);
        assert_eq!(error.code(), "vehicle_rejected");
        assert_eq!(error.params().get("result"), Some(&"denied".into()));
    }

    /// Spec A-22: only the server says where a command came from.
    #[test]
    fn a22_client_cannot_set_source() {
        for body in [
            r#"{"verb":"arm","source":"pad_order"}"#,
            r#"{"verb":"mission_start","source":"operator"}"#,
            r#"{"verb":"land_here","lat":1,"lon":2,"source":"land_here"}"#,
        ] {
            let error = parse(body).unwrap_err();
            assert_eq!(error, CommandError::InvalidCommand, "{body}");
            assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn a_value_out_of_range_names_its_field() {
        assert_eq!(
            parse(r#"{"verb":"goto","lat":91,"lon":2,"alt_m":10}"#),
            Err(CommandError::InvalidParam("lat"))
        );
        assert_eq!(
            parse(r#"{"verb":"motor_test","motor":1,"throttle_pct":31,"duration_s":1}"#),
            Err(CommandError::InvalidParam("throttle_pct"))
        );
        assert_eq!(
            parse(r#"{"verb":"set_yaw","heading_deg":-10}"#),
            Err(CommandError::InvalidParam("heading_deg")),
            "an absolute heading is 0 to 360"
        );
        assert!(parse(r#"{"verb":"set_yaw","heading_deg":-10,"relative":true}"#).is_ok());
        assert_eq!(
            parse(r#"{"verb":"change_speed","mps":0}"#),
            Err(CommandError::InvalidParam("mps"))
        );
        assert_eq!(
            CommandError::InvalidParam("mps").status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn ambiguity_and_no_ack_are_never_success() {
        for error in [
            SendError::AckAmbiguous,
            SendError::NoAck,
            SendError::Superseded,
        ] {
            let error = CommandError::Issue(IssueError::Send(error));
            assert!(!error.status().is_success(), "{}", error.code());
        }
        assert_eq!(
            CommandError::Issue(IssueError::Send(SendError::AckAmbiguous)).code(),
            "ack_ambiguous"
        );
    }

    #[test]
    fn every_situation_is_an_ops_row_of_the_table() {
        let table = include_str!("../../../../parity/error_semantics/table.tsv");
        for situation in CommandError::situations() {
            assert!(
                table.lines().any(|line| {
                    let mut cells = line.split('\t');
                    cells.next() == Some(situation) && cells.nth(2) == Some("ops")
                }),
                "{situation} is not an ops row of table.tsv"
            );
        }
    }
}
