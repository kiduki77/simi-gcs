//! `POST /vehicles/{sysid}/mission/verify` (MIS-24, G4-10): the vehicle's mission read back and
//! compared, wire against wire, with the newest upload row it may hold. The verdict is kept on
//! that row as `last_verify`.

use std::time::Instant;

use axum::http::StatusCode;
use ops_api::{Downloaded, LinkUnavailable, MissionError, Sysid};
use serde::Serialize;
use serde_json::{Value, json};
use simi_http::{Actor, DomainError, EventKind, Params, record_audit};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_mavlink::{Firmware, Profile, WireItem};
use simi_store::rusqlite::{self, params};
use simi_store::{Durability, Store, StoreError};
use utoipa::ToSchema;

use super::http::UploadApi;
use super::{
    MissionUploadRecord, Row, StateRefusal, UploadError, UploadedItem, actor_name, now_ms,
    uploaded_item, uploaded_items,
};
use crate::safety::FirmwareName;

/// What one verify found. `first_seq` is a wire seq: on ArduPilot the plan item's index plus one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VerifyResult {
    Match,
    Differs { first_seq: u32 },
    NoRecord,
}

/// A verdict as an upload row keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MissionVerdict {
    Match,
    Differs { first_seq: u32 },
}

/// The last finished verify of one upload row. It speaks only for that row.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct LastVerify {
    pub result: MissionVerdict,
    /// Unix milliseconds.
    pub at_ms: i64,
    /// The user name of who verified.
    pub actor: String,
}

/// The mission as the vehicle answered it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReadMission {
    /// Every MISSION_ITEM_INT with the vehicle's own seq.
    pub wire: Vec<UploadedItem>,
    /// The logical items, `null` when the firmware's codec could not decode the wire.
    pub items: Option<Vec<UploadedItem>>,
    /// The codec's error code when `items` is `null`.
    pub decode_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct MissionVerification {
    pub result: VerifyResult,
    /// The upload row compared with, with its `last_verify` after this verify. `null` when the
    /// vehicle has no row to compare with.
    #[schema(value_type = Option<MissionUploadRecord>)]
    pub upload: Option<Value>,
    pub read: ReadMission,
    /// Whether this verify wrote the row's `last_verify`.
    pub recorded: bool,
}

// ---------------------------------------------------------------------------------------------
// The comparison.

/// Coordinates within 20 × 1e-7 degrees, about 0.22 m.
const COORD_E7: i64 = 20;
const ALT_M: f64 = 0.5;
const PARAM: f64 = 0.01;

/// A way a firmware was measured to store an item otherwise than it was sent. Every other cell is
/// compared strictly, so an unmeasured rewrite shows as a false `differs`, never as a false
/// `match`.
#[derive(Debug, Clone, Copy)]
enum Rewrite {
    /// `firmware` keeps `command`, sent in frame `sent`, in frame `read`.
    Frame {
        firmware: Firmware,
        command: MavCmd,
        sent: MavFrame,
        read: MavFrame,
    },
    /// `firmware` does not keep parameter `param` (1 to 4) of `command` as sent.
    Param {
        firmware: Firmware,
        command: MavCmd,
        param: usize,
    },
}

/// ArduPilot keeps a command sent in the mission frame in frame 0 (the old GCS's SITL rule,
/// `tests/e2e/mission_roundtrip_wire.py:564-565`, and `mission_verify.py` for DO_SET_ROI).
const fn ardupilot_global(command: MavCmd) -> Rewrite {
    Rewrite::Frame {
        firmware: Firmware::ArduPilot,
        command,
        sent: MavFrame::MAV_FRAME_MISSION,
        read: MavFrame::MAV_FRAME_GLOBAL,
    }
}

#[expect(deprecated, reason = "the old GCS's rule names DO_MOUNT_CONTROL")]
const STORAGE_REWRITES: &[Rewrite] = &[
    ardupilot_global(MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH),
    ardupilot_global(MavCmd::MAV_CMD_NAV_DELAY),
    ardupilot_global(MavCmd::MAV_CMD_CONDITION_YAW),
    ardupilot_global(MavCmd::MAV_CMD_DO_JUMP),
    ardupilot_global(MavCmd::MAV_CMD_DO_CHANGE_SPEED),
    ardupilot_global(MavCmd::MAV_CMD_DO_MOUNT_CONTROL),
    ardupilot_global(MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST),
    ardupilot_global(MavCmd::MAV_CMD_VIDEO_START_CAPTURE),
    ardupilot_global(MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE),
    ardupilot_global(MavCmd::MAV_CMD_DO_SET_ROI),
    // The loiter radius (`mission_roundtrip_wire.py` UNCHECKED_PARAMS).
    Rewrite::Param {
        firmware: Firmware::ArduPilot,
        command: MavCmd::MAV_CMD_NAV_LOITER_TIME,
        param: 3,
    },
    Rewrite::Param {
        firmware: Firmware::Px4,
        command: MavCmd::MAV_CMD_NAV_LOITER_TIME,
        param: 3,
    },
    // "Heading required" reads back 0 (`mission_verify.py`).
    Rewrite::Param {
        firmware: Firmware::ArduPilot,
        command: MavCmd::MAV_CMD_NAV_LOITER_TO_ALT,
        param: 1,
    },
    // The yaw sent as 0 reads back 1 (`mission_verify.py`).
    Rewrite::Param {
        firmware: Firmware::ArduPilot,
        command: MavCmd::MAV_CMD_NAV_LAND,
        param: 4,
    },
];

/// The vehicle's mission `read` against the `recorded` wire of an upload to the same firmware,
/// seq by seq from 0.
pub(crate) fn compare(
    firmware: Firmware,
    recorded: &[UploadedItem],
    read: &[UploadedItem],
) -> MissionVerdict {
    let first =
        (0..recorded.len().max(read.len())).find(|&seq| match (recorded.get(seq), read.get(seq)) {
            (Some(sent), Some(held)) => !same_item(firmware, seq, sent, held),
            _ => true,
        });
    match first {
        None => MissionVerdict::Match,
        Some(seq) => MissionVerdict::Differs {
            first_seq: seq as u32,
        },
    }
}

fn same_item(firmware: Firmware, seq: usize, sent: &UploadedItem, held: &UploadedItem) -> bool {
    if sent.command != held.command {
        return false;
    }
    // ArduPilot keeps its own home at seq 0.
    if firmware == Firmware::ArduPilot && seq == 0 {
        return true;
    }
    let params = [
        (sent.param1, held.param1),
        (sent.param2, held.param2),
        (sent.param3, held.param3),
        (sent.param4, held.param4),
    ];
    sent.autocontinue == held.autocontinue
        && same_frame(firmware, sent, held)
        && (i64::from(sent.x) - i64::from(held.x)).abs() <= COORD_E7
        && (i64::from(sent.y) - i64::from(held.y)).abs() <= COORD_E7
        && same_altitude(sent.z, held.z)
        && params
            .iter()
            .enumerate()
            .all(|(index, &(sent_value, held_value))| {
                unchecked_param(firmware, sent.command, index + 1)
                    || same_param(sent_value, held_value)
            })
}

fn same_frame(firmware: Firmware, sent: &UploadedItem, held: &UploadedItem) -> bool {
    sent.frame == held.frame
        || STORAGE_REWRITES.iter().any(|rewrite| {
            matches!(*rewrite, Rewrite::Frame { firmware: f, command, sent: s, read: r }
                if f == firmware
                    && command as u32 == sent.command
                    && s as u32 == sent.frame
                    && r as u32 == held.frame)
        })
}

fn unchecked_param(firmware: Firmware, command: u32, param: usize) -> bool {
    STORAGE_REWRITES.iter().any(|rewrite| {
        matches!(*rewrite, Rewrite::Param { firmware: f, command: c, param: p }
            if f == firmware && c as u32 == command && p == param)
    })
}

fn same_altitude(sent: Option<f64>, held: Option<f64>) -> bool {
    match (sent, held) {
        (None, None) => true,
        (Some(sent), Some(held)) => (sent - held).abs() <= ALT_M,
        _ => false,
    }
}

/// A parameter sent as "leave as is" may come back as 0.
fn same_param(sent: Option<f64>, held: Option<f64>) -> bool {
    match (sent, held) {
        (None, None) => true,
        (None, Some(held)) => held == 0.0,
        (Some(_), None) => false,
        (Some(sent), Some(held)) => (sent - held).abs() <= PARAM,
    }
}

// ---------------------------------------------------------------------------------------------
// Refusals.

/// Why a verify refused or its read failed. A failed read never names what the vehicle holds: a
/// read does not change it.
#[derive(Debug, Clone, PartialEq)]
pub enum VerifyError {
    UnknownVehicle,
    Link(LinkUnavailable),
    ProfileUnresolved,
    VehicleUnsupported { mav_type: u8 },
    Busy,
    Storage,
    Read(MissionError),
}

impl VerifyError {
    /// The upload's refusal with the same code and status.
    fn as_upload(&self) -> UploadError {
        match *self {
            Self::UnknownVehicle => UploadError::UnknownVehicle,
            Self::Link(reason) => UploadError::Link(reason),
            Self::ProfileUnresolved => UploadError::ProfileUnresolved,
            Self::VehicleUnsupported { mav_type } => UploadError::VehicleUnsupported { mav_type },
            Self::Busy => UploadError::Busy,
            Self::Storage => UploadError::Storage,
            Self::Read(error) => UploadError::Transfer(error),
        }
    }
}

impl DomainError for VerifyError {
    fn code(&self) -> &'static str {
        self.as_upload().code()
    }

    fn status(&self) -> StatusCode {
        self.as_upload().status()
    }

    fn params(&self) -> Params {
        match self {
            Self::Read(MissionError::Rejected { result, .. }) => {
                let mut params = Params::new();
                params.insert("result".to_owned(), json!(format!("{result:?}")));
                params
            }
            Self::Read(_) => Params::new(),
            _ => self.as_upload().params(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "vehicle_missions_get_uploaded_vehicle_mission_no_uploaded_mission",
            "vehicle_missions_verify_vehicle_mission_no_uploaded_mission",
        ]
    }
}

impl From<StateRefusal> for VerifyError {
    fn from(refusal: StateRefusal) -> VerifyError {
        match refusal {
            StateRefusal::UnknownVehicle => VerifyError::UnknownVehicle,
            StateRefusal::Link(reason) => VerifyError::Link(reason),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The pipeline.

const VERIFY: EventKind = EventKind::setting("ops.mission.verify");

/// The row a verify compares with: the vehicle's newest upload row that the vehicle may hold.
struct Baseline {
    id: i64,
    /// The row as the list shows it.
    record: Value,
    firmware: Firmware,
    wire: Vec<UploadedItem>,
    /// A mission clear (G4-11) was ACCEPTED after this upload.
    cleared: bool,
}

impl Baseline {
    /// What the vehicle should hold: the row's wire, or after a clear nothing but ArduPilot's own
    /// home at seq 0.
    fn expected(&self) -> &[UploadedItem] {
        match (self.cleared, self.firmware) {
            (false, _) => &self.wire,
            (true, Firmware::ArduPilot) => &self.wire[..self.wire.len().min(1)],
            (true, Firmware::Px4) => &[],
        }
    }
}

/// Every step from the vehicle's state to the recorded verdict, in the order of the design (§3).
/// The caller holds the vehicle's upload slot and runs this to its end even when its own caller
/// leaves.
pub(crate) async fn verify(
    api: &UploadApi,
    sysid: Sysid,
    actor: Actor,
) -> Result<MissionVerification, VerifyError> {
    let state = api.vehicle.state(sysid, Instant::now())?;
    let firmware = match state.profile {
        Profile::Unresolved => return Err(VerifyError::ProfileUnresolved),
        Profile::Unsupported { mav_type } => {
            return Err(VerifyError::VehicleUnsupported { mav_type });
        }
        Profile::Resolved { firmware } => firmware,
    };
    let baseline = baseline(&api.store, sysid).await.map_err(|error| {
        tracing::error!(%error, sysid = sysid.get(), "mission verify baseline unreadable");
        VerifyError::Storage
    })?;
    let downloaded = api
        .vehicle
        .download_mission(sysid)
        .await
        .map_err(VerifyError::Read)?;
    let read = read_mission(downloaded);

    let Some(mut baseline) = baseline else {
        return Ok(MissionVerification {
            result: VerifyResult::NoRecord,
            upload: None,
            read,
            recorded: false,
        });
    };
    let verdict = if firmware == baseline.firmware {
        compare(firmware, baseline.expected(), &read.wire)
    } else {
        MissionVerdict::Differs { first_seq: 0 }
    };
    let last = LastVerify {
        result: verdict,
        at_ms: now_ms().unwrap_or_default(),
        actor: actor_name(&actor),
    };
    let recorded = keep(&api.store, &actor, sysid, baseline.id, &last)
        .await
        .inspect_err(|error| {
            tracing::error!(%error, upload_id = baseline.id, "mission verify not recorded");
        })
        .is_ok();
    if recorded && let Value::Object(record) = &mut baseline.record {
        record.insert("last_verify".to_owned(), json!(last));
    }
    Ok(MissionVerification {
        result: match verdict {
            MissionVerdict::Match => VerifyResult::Match,
            MissionVerdict::Differs { first_seq } => VerifyResult::Differs { first_seq },
        },
        upload: Some(baseline.record),
        read,
        recorded,
    })
}

fn read_mission(downloaded: Downloaded<Vec<WireItem>>) -> ReadMission {
    let wire = downloaded
        .wire
        .iter()
        .map(|item| uploaded_item(u32::from(item.seq), &WireItem::from_wire(item)))
        .collect();
    let (items, decode_error) = match downloaded.decoded {
        Ok(items) => (Some(uploaded_items(&items)), None),
        Err(error) => (None, Some(error.code().to_owned())),
    };
    ReadMission {
        wire,
        items,
        decode_error,
    }
}

/// The vehicle's newest row that is not a failure which left the vehicle untouched. A row that
/// cannot be read is an error, as the list treats it.
async fn baseline(store: &Store, sysid: Sysid) -> Result<Option<Baseline>, StoreError> {
    let sysid = i64::from(sysid.get());
    let row = store
        .read(move |conn| {
            let mut statement = conn.prepare_cached(&format!(
                "SELECT {} FROM mission_uploads WHERE sysid = ?1 ORDER BY id DESC",
                Row::COLUMNS
            ))?;
            let mut rows = statement.query_map([sysid], Row::read)?;
            for row in &mut rows {
                let row = row?;
                if !row.untouched_failure()? {
                    return Ok(Some(row));
                }
            }
            Ok::<_, StoreError>(None)
        })
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id = row.id;
    let cleared = row.cleared_at_ms.is_some();
    let record = row.record()?;
    let firmware: FirmwareName =
        serde_json::from_value(record["firmware"].clone()).map_err(super::corrupt)?;
    let wire: Vec<UploadedItem> =
        serde_json::from_value(record["wire"].clone()).map_err(super::corrupt)?;
    Ok(Some(Baseline {
        id,
        record,
        firmware: match firmware {
            FirmwareName::ArduPilot => Firmware::ArduPilot,
            FirmwareName::Px4 => Firmware::Px4,
        },
        wire,
        cleared,
    }))
}

/// `last` on row `id` with its audit, in one durable transaction.
async fn keep(
    store: &Store,
    actor: &Actor,
    sysid: Sysid,
    id: i64,
    last: &LastVerify,
) -> Result<(), StoreError> {
    let text = json!(last).to_string();
    let (result, first_seq) = match last.result {
        MissionVerdict::Match => ("match", None),
        MissionVerdict::Differs { first_seq } => ("differs", Some(first_seq)),
    };
    let audit = json!({
        "sysid": sysid.get(),
        "upload_id": id,
        "result": result,
        "first_seq": first_seq,
    });
    let target = format!("/api/ops/v1/vehicles/{}/mission/verify", sysid.get());
    let actor = actor.clone();
    store
        .write(Durability::Critical, move |tx| {
            let changed = tx.execute(
                "UPDATE mission_uploads SET last_verify_json = ?2 WHERE id = ?1",
                params![id, text],
            )?;
            if changed != 1 {
                return Err(StoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows));
            }
            record_audit(tx, &actor, VERIFY, &target, &audit)?;
            Ok(())
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(seq: u32, frame: MavFrame, command: MavCmd) -> UploadedItem {
        UploadedItem {
            seq,
            frame: frame as u32,
            command: command as u32,
            current: 0,
            autocontinue: 1,
            param1: Some(0.0),
            param2: None,
            param3: Some(0.0),
            param4: None,
            x: 375_000_000,
            y: 1_274_500_000,
            z: Some(30.0),
        }
    }

    fn mission() -> Vec<UploadedItem> {
        vec![
            item(0, MavFrame::MAV_FRAME_GLOBAL, MavCmd::MAV_CMD_NAV_WAYPOINT),
            item(
                1,
                MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
                MavCmd::MAV_CMD_NAV_WAYPOINT,
            ),
            item(2, MavFrame::MAV_FRAME_MISSION, MavCmd::MAV_CMD_DO_JUMP),
            item(
                3,
                MavFrame::MAV_FRAME_MISSION,
                MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
            ),
        ]
    }

    fn with(edit: impl FnOnce(&mut Vec<UploadedItem>)) -> Vec<UploadedItem> {
        let mut items = mission();
        edit(&mut items);
        items
    }

    #[test]
    fn the_same_mission_matches_and_empty_matches_empty() {
        for firmware in [Firmware::ArduPilot, Firmware::Px4] {
            assert_eq!(
                compare(firmware, &mission(), &mission()),
                MissionVerdict::Match
            );
            assert_eq!(compare(firmware, &[], &[]), MissionVerdict::Match);
        }
    }

    #[test]
    fn a_missing_or_extra_item_differs_at_its_seq() {
        let sent = mission();
        let differs = |first_seq| MissionVerdict::Differs { first_seq };
        assert_eq!(compare(Firmware::Px4, &sent, &sent[..2]), differs(2));
        assert_eq!(compare(Firmware::Px4, &sent[..3], &sent), differs(3));
        assert_eq!(compare(Firmware::Px4, &sent, &[]), differs(0));
    }

    #[test]
    fn only_ardupilot_seq_0_is_compared_by_command_alone() {
        let home = with(|items| {
            items[0].x += 1_000;
            items[0].frame = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT as u32;
        });
        assert_eq!(
            compare(Firmware::ArduPilot, &mission(), &home),
            MissionVerdict::Match
        );
        assert_eq!(
            compare(Firmware::Px4, &mission(), &home),
            MissionVerdict::Differs { first_seq: 0 }
        );
        let other = with(|items| items[0].command = MavCmd::MAV_CMD_NAV_TAKEOFF as u32);
        assert_eq!(
            compare(Firmware::ArduPilot, &mission(), &other),
            MissionVerdict::Differs { first_seq: 0 }
        );
    }

    #[test]
    fn listed_frame_rewrites_hold_for_their_firmware_and_direction_only() {
        let global =
            |seq: usize| with(|items| items[seq].frame = MavFrame::MAV_FRAME_GLOBAL as u32);
        assert_eq!(
            compare(Firmware::ArduPilot, &mission(), &global(2)),
            MissionVerdict::Match
        );
        assert_eq!(
            compare(Firmware::ArduPilot, &mission(), &global(3)),
            MissionVerdict::Match
        );
        assert_eq!(
            compare(Firmware::Px4, &mission(), &global(2)),
            MissionVerdict::Differs { first_seq: 2 }
        );
        assert_eq!(
            compare(Firmware::ArduPilot, &global(2), &mission()),
            MissionVerdict::Differs { first_seq: 2 },
            "frame 0 sent and 2 read is not listed"
        );
    }

    #[test]
    fn the_loiter_radius_is_not_compared() {
        let loiter = |radius| {
            with(|items| {
                items[1].command = MavCmd::MAV_CMD_NAV_LOITER_TIME as u32;
                items[1].param3 = radius;
            })
        };
        assert_eq!(
            compare(Firmware::Px4, &loiter(Some(0.0)), &loiter(Some(25.0))),
            MissionVerdict::Match
        );
        assert_eq!(
            compare(Firmware::Px4, &loiter(Some(0.0)), &loiter(None)),
            MissionVerdict::Match
        );
        let waypoint = with(|items| items[1].param3 = Some(25.0));
        assert_eq!(
            compare(Firmware::Px4, &mission(), &waypoint),
            MissionVerdict::Differs { first_seq: 1 }
        );
    }

    #[test]
    fn land_yaw_is_not_compared_on_ardupilot_only() {
        let land = |yaw| {
            with(|items| {
                items[1].command = MavCmd::MAV_CMD_NAV_LAND as u32;
                items[1].param4 = yaw;
            })
        };
        assert_eq!(
            compare(Firmware::ArduPilot, &land(Some(0.0)), &land(Some(1.0))),
            MissionVerdict::Match
        );
        assert_eq!(
            compare(Firmware::Px4, &land(Some(0.0)), &land(Some(1.0))),
            MissionVerdict::Differs { first_seq: 1 }
        );
    }

    #[test]
    fn loiter_to_alt_heading_is_not_compared_on_ardupilot_only() {
        let to_alt = |heading| {
            with(|items| {
                items[1].command = MavCmd::MAV_CMD_NAV_LOITER_TO_ALT as u32;
                items[1].param1 = heading;
            })
        };
        assert_eq!(
            compare(Firmware::ArduPilot, &to_alt(Some(1.0)), &to_alt(Some(0.0))),
            MissionVerdict::Match
        );
        assert_eq!(
            compare(Firmware::Px4, &to_alt(Some(1.0)), &to_alt(Some(0.0))),
            MissionVerdict::Differs { first_seq: 1 }
        );
    }

    #[test]
    #[expect(deprecated, reason = "the planner sends DO_SET_ROI")]
    fn ardupilot_keeps_a_region_of_interest_in_frame_0() {
        let roi = |frame: MavFrame| {
            with(|items| {
                items[2].command = MavCmd::MAV_CMD_DO_SET_ROI as u32;
                items[2].frame = frame as u32;
            })
        };
        let sent = roi(MavFrame::MAV_FRAME_MISSION);
        assert_eq!(
            compare(Firmware::ArduPilot, &sent, &roi(MavFrame::MAV_FRAME_GLOBAL)),
            MissionVerdict::Match
        );
        assert_eq!(
            compare(
                Firmware::ArduPilot,
                &sent,
                &roi(MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT)
            ),
            MissionVerdict::Differs { first_seq: 2 }
        );
    }

    type Edit = fn(&mut UploadedItem);

    #[test]
    fn tolerances_are_inclusive_bounds() {
        let cases: [(&str, Edit, bool); 8] = [
            ("y 20", |item| item.y -= 20, true),
            ("y 21", |item| item.y -= 21, false),
            ("z -0.5", |item| item.z = Some(29.5), true),
            ("z -0.6", |item| item.z = Some(29.4), false),
            ("param 0.01", |item| item.param1 = Some(-0.01), true),
            ("param 0.011", |item| item.param1 = Some(0.011), false),
            ("unset param read 0", |item| item.param2 = Some(0.0), true),
            (
                "unset param read 0.001",
                |item| item.param2 = Some(0.001),
                false,
            ),
        ];
        for (name, edit, matches) in cases {
            let held = with(|items| edit(&mut items[1]));
            let verdict = compare(Firmware::ArduPilot, &mission(), &held);
            assert_eq!(
                verdict == MissionVerdict::Match,
                matches,
                "{name}: {verdict:?}"
            );
        }
    }

    #[test]
    fn a_failed_read_names_no_onboard_state() {
        let read = VerifyError::Read(MissionError::NoResponse {
            onboard: ops_api::Onboard::Unknown,
        });
        assert_eq!(read.code(), "mission_no_response");
        assert_eq!(read.status(), StatusCode::GATEWAY_TIMEOUT);
        assert!(read.params().is_empty());
    }
}
