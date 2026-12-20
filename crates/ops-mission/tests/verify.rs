//! G4-10 mission verify, rows V1 to V14 of the design: the route over the fake vehicle port, whose
//! read answers the mission the vehicle holds. A test changes that mission the way another GCS or
//! the firmware would, holds or fails the read, and reads the verdict back from the response, the
//! upload list and the audit.

mod safety_support;
mod upload_support;

use std::sync::Arc;

use ops_api::{Airborne, LinkUnavailable, MissionError, Onboard};
use safety_support::{Vehicle, version};
use serde_json::{Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame, MavMissionResult};
use simi_mavlink::{Firmware, WireItem};
use upload_support::{
    GROUND_M, HOME, UploadRig, flat, ground, hop, plan, refusal, request, same_items, step,
    takeoff, waypoint,
};

const VERIFY_AUDIT: &str = "ops.mission.verify";

const WAYPOINT: u32 = 16;
const LOITER_TIME: u32 = 19;
const RTL: u32 = 20;
const TAKEOFF: u32 = 22;
const CHANGE_SPEED: u32 = 178;
const SET_ROI: u32 = 201;

/// 50 m north in 1e-7 degrees.
const FIFTY_M_E7: i32 = 4_492;

fn matched() -> Value {
    json!({ "state": "match" })
}

fn differs(seq: usize) -> Value {
    json!({ "state": "differs", "first_seq": seq })
}

/// The seq of the first item after seq 0 that carries `command`.
fn seq_of(items: &[WireItem], command: u32) -> usize {
    items
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, item)| item.command as u32 == command)
        .map(|(seq, _)| seq)
        .unwrap_or_else(|| panic!("no command {command} in {items:?}"))
}

/// The seq of the last item that carries `command`.
fn last_seq_of(items: &[WireItem], command: u32) -> usize {
    items
        .iter()
        .rposition(|item| item.command as u32 == command)
        .unwrap_or_else(|| panic!("no command {command} in {items:?}"))
}

/// ArduPilot keeps its own home at seq 0 in place of the placeholder the upload sent.
fn real_home(items: &mut [WireItem]) {
    items[0].x = (HOME.lat_deg * 1e7).round() as i32;
    items[0].y = (HOME.lon_deg * 1e7).round() as i32;
    items[0].z = GROUND_M;
}

fn change_speed(mps: f64) -> Value {
    step(
        "speed",
        json!({ "kind": "change_speed", "speed_type": "groundspeed", "speed_mps": mps }),
    )
}

fn loiter_time(lat: f64, lon: f64) -> Value {
    step(
        "loiter",
        json!({ "kind": "loiter_time", "at": { "lat_deg": lat, "lon_deg": lon },
                "alt": { "m": 50.0, "frame": "relative" }, "time_s": 10.0 }),
    )
}

fn set_roi(lat: f64, lon: f64) -> Value {
    step(
        "roi",
        json!({ "kind": "set_roi", "at": { "lat_deg": lat, "lon_deg": lon },
                "alt": { "m": 0.0, "frame": "relative" } }),
    )
}

/// [`hop`] with a speed change to 5 m/s, a timed loiter and, where the firmware takes one, a
/// region of interest, so the wire carries the commands the exceptions of the comparison name.
fn rich(firmware: Firmware) -> Value {
    let mut head = vec![
        takeoff(30.0),
        change_speed(5.0),
        waypoint("w0", 37.505, 127.445, 50.0, "relative"),
        loiter_time(37.505, 127.45),
    ];
    if firmware == Firmware::ArduPilot {
        head.push(set_roi(37.506, 127.447));
    }
    head.push(waypoint("w1", 37.506, 127.45, 50.0, "relative"));
    plan(&head, "rtl", &json!({ "rtl_alt_m": 40.0 }))
}

/// [`hop`] with its last waypoint 50 m further north.
fn moved_hop() -> Value {
    plan(
        &[
            takeoff(30.0),
            waypoint("w0", 37.505, 127.445, 50.0, "relative"),
            waypoint("w1", 37.505_45, 127.45, 50.0, "relative"),
        ],
        "rtl",
        &json!({ "rtl_alt_m": 40.0 }),
    )
}

async fn px4() -> UploadRig {
    UploadRig::new(Vehicle::px4(), ground(flat)).await
}

/// Uploads `mission` and returns the record the upload answered.
async fn uploaded(up: &UploadRig, mission: Value) -> Value {
    let key = up.save(mission).await;
    let (status, record) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{record}");
    record
}

/// A verify that answered 200.
async fn verified(up: &UploadRig) -> Value {
    let (status, body) = up.verify().await;
    assert_eq!(status, 200, "{body}");
    body
}

/// The vehicle holds `items`; the verify answers `differs` at `seq`.
async fn differs_at(up: &UploadRig, items: Vec<WireItem>, seq: usize, cell: &str) {
    up.uploads.set_onboard(items);
    let (status, body) = up.verify().await;
    assert_eq!(status, 200, "{cell}: {body}");
    assert_eq!(body["result"], differs(seq), "{cell}: {body}");
}

fn foreign_mission() -> Vec<WireItem> {
    let at = |frame, command, x, y, z| WireItem {
        frame,
        command,
        current: 0,
        autocontinue: 1,
        params: [0.0; 4],
        x,
        y,
        z,
    };
    vec![
        at(
            MavFrame::MAV_FRAME_GLOBAL,
            MavCmd::MAV_CMD_NAV_WAYPOINT,
            375_000_000,
            1_274_400_000,
            GROUND_M,
        ),
        at(
            MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
            MavCmd::MAV_CMD_NAV_TAKEOFF,
            0,
            0,
            20.0,
        ),
        at(
            MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
            MavCmd::MAV_CMD_NAV_WAYPOINT,
            375_100_000,
            1_274_500_000,
            40.0,
        ),
    ]
}

/// V1.
#[tokio::test]
async fn verify_matches_own_upload() {
    let up = UploadRig::ardupilot().await;
    let record = uploaded(&up, hop()).await;
    up.uploads.edit_onboard(|items| real_home(items));
    let onboard = up.uploads.onboard();

    let body = verified(&up).await;

    assert_eq!(body["result"], matched(), "{body}");
    assert_eq!(body["upload"]["id"], record["id"], "{body}");
    assert!(
        same_items(&body["read"]["wire"], &onboard),
        "the read is the vehicle's, seq included: {}",
        body["read"]["wire"]
    );
    assert!(
        same_items(&body["read"]["items"], &up.uploads.logical()[0]),
        "{body}"
    );
    assert!(body["read"]["decode_error"].is_null(), "{body}");
    assert_eq!(body["recorded"], true, "{body}");

    let records = up.records().await;
    assert_eq!(records.len(), 1, "{records:?}");
    let last = &records[0]["last_verify"];
    assert_eq!(last["result"], matched(), "{last}");
    assert_eq!(last["actor"], "operator", "{last}");
    assert!(
        last["at_ms"].as_i64() >= record["finished_at_ms"].as_i64(),
        "{last}"
    );
    assert_eq!(
        body["upload"], records[0],
        "the response carries the row as the list shows it"
    );

    let audits = up.audits(VERIFY_AUDIT).await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["sysid"], 1, "{audits:?}");
    assert_eq!(audits[0]["upload_id"], record["id"], "{audits:?}");
    assert_eq!(audits[0]["result"], "match", "{audits:?}");
}

/// V2.
#[tokio::test]
async fn verify_detects_foreign_upload() {
    let up = UploadRig::ardupilot().await;
    uploaded(&up, hop()).await;
    let mut foreign = up.uploads.onboard();
    real_home(&mut foreign);
    let k = seq_of(&foreign, WAYPOINT);
    foreign[k].x += FIFTY_M_E7;
    up.uploads.set_onboard(foreign.clone());

    let body = verified(&up).await;

    assert_eq!(body["result"], differs(k), "{body}");
    assert!(
        same_items(&body["read"]["wire"], &foreign),
        "the read is the changed mission: {}",
        body["read"]["wire"]
    );
    let records = up.records().await;
    assert_eq!(
        records[0]["last_verify"]["result"],
        differs(k),
        "{records:?}"
    );
}

/// V3.
#[tokio::test]
async fn verify_without_record_reads_mission() {
    let up = UploadRig::ardupilot().await;
    let foreign = foreign_mission();
    up.uploads.set_onboard(foreign.clone());

    let body = verified(&up).await;

    assert_eq!(body["result"], json!({ "state": "no_record" }), "{body}");
    assert!(body["upload"].is_null(), "{body}");
    assert!(same_items(&body["read"]["wire"], &foreign), "{body}");
    assert_eq!(body["recorded"], false, "{body}");
    assert!(up.records().await.is_empty(), "no row is made");
    assert!(up.audits(VERIFY_AUDIT).await.is_empty());
}

/// V4.
#[tokio::test]
async fn verify_partial_mission_differs() {
    let up = UploadRig::ardupilot().await;
    uploaded(&up, hop()).await;
    let mut full = up.uploads.onboard();
    real_home(&mut full);
    let len = full.len();
    assert!(len >= 4, "{full:?}");

    differs_at(&up, full[..len - 2].to_vec(), len - 2, "shorter").await;
    let mut longer = full.clone();
    longer.push(full[2]);
    differs_at(&up, longer, len, "longer").await;
    differs_at(&up, full[..1].to_vec(), 1, "ArduPilot home only").await;

    let up = px4().await;
    uploaded(&up, hop()).await;
    differs_at(&up, Vec::new(), 0, "PX4 empty").await;
}

/// V5. Every listed exception at once, on both firmwares.
#[tokio::test]
async fn verify_tolerates_measured_storage_rewrites() {
    for firmware in [Firmware::ArduPilot, Firmware::Px4] {
        let up = match firmware {
            Firmware::ArduPilot => UploadRig::ardupilot().await,
            Firmware::Px4 => px4().await,
        };
        uploaded(&up, rich(firmware)).await;
        let mut items = up.uploads.onboard();

        let mut unset = 0;
        for param in items.iter_mut().flat_map(|item| item.params.iter_mut()) {
            if param.is_nan() {
                *param = 0.0;
                unset += 1;
            }
        }
        assert!(unset > 0, "the waypoints leave their heading unset");
        if firmware == Firmware::ArduPilot {
            real_home(&mut items);
            let speed = seq_of(&items, CHANGE_SPEED);
            assert_eq!(items[speed].frame, MavFrame::MAV_FRAME_MISSION);
            items[speed].frame = MavFrame::MAV_FRAME_GLOBAL;
        }
        let loiter = seq_of(&items, LOITER_TIME);
        items[loiter].params[2] += 3.0;
        let w0 = seq_of(&items, WAYPOINT);
        assert_eq!(items[w0].params[0], 0.0, "no hold at w0");
        items[w0].x += 20;
        items[w0].z += 0.5;
        items[w0].params[0] += 0.01;
        items[w0].current = 1;
        let w1 = last_seq_of(&items, WAYPOINT);
        items[w1].y -= 20;
        up.uploads.set_onboard(items);

        let body = verified(&up).await;

        assert_eq!(body["result"], matched(), "{firmware:?}: {body}");
    }
}

/// V6. One cell outside the table at a time, from the mission as the vehicle stored it.
#[tokio::test]
async fn verify_strict_beyond_the_table() {
    let up = UploadRig::ardupilot().await;
    let record = uploaded(&up, rich(Firmware::ArduPilot)).await;
    let mut base = up.uploads.onboard();
    real_home(&mut base);
    let takeoff = seq_of(&base, TAKEOFF);
    let speed = seq_of(&base, CHANGE_SPEED);
    let w0 = seq_of(&base, WAYPOINT);
    let roi = seq_of(&base, SET_ROI);
    let rtl = seq_of(&base, RTL);
    assert_eq!(base[w0].frame, MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT);
    assert_eq!(base[roi].frame, MavFrame::MAV_FRAME_MISSION);
    assert_eq!(base[speed].params[1], 5.0);
    assert!(base[w0].params[3].is_nan());
    assert_eq!(base[takeoff].z, 30.0);

    let cell = |edit: &dyn Fn(&mut Vec<WireItem>)| {
        let mut items = base.clone();
        edit(&mut items);
        items
    };
    let cases: Vec<(&str, Vec<WireItem>, usize)> = vec![
        (
            "command",
            cell(&|items| items[w0].command = MavCmd::MAV_CMD_NAV_LOITER_UNLIM),
            w0,
        ),
        (
            "position command frame 3 to 0",
            cell(&|items| items[w0].frame = MavFrame::MAV_FRAME_GLOBAL),
            w0,
        ),
        (
            "DO_SET_ROI frame 2 to 3",
            cell(&|items| items[roi].frame = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT),
            roi,
        ),
        ("x 21", cell(&|items| items[w0].x += 21), w0),
        ("z 0.6", cell(&|items| items[w0].z += 0.6), w0),
        ("param 0.02", cell(&|items| items[w0].params[0] += 0.02), w0),
        (
            "sent 5, read null",
            cell(&|items| items[speed].params[1] = f32::NAN),
            speed,
        ),
        (
            "sent null, read 5",
            cell(&|items| items[w0].params[3] = 5.0),
            w0,
        ),
        (
            "z 30, read null",
            cell(&|items| items[takeoff].z = f32::NAN),
            takeoff,
        ),
        (
            "autocontinue",
            cell(&|items| items[w0].autocontinue = 0),
            w0,
        ),
    ];
    for (name, items, seq) in cases {
        differs_at(&up, items, seq, name).await;
    }

    // A command the exceptions do not list, recorded in the mission frame.
    let id = record["id"].as_i64().unwrap();
    let mut wire = up.records().await[0]["wire"].clone();
    wire[speed]["command"] = json!(MavCmd::MAV_CMD_DO_SET_SERVO as u32);
    up.rewrite_wire(id, &wire).await;
    let servo = cell(&|items| items[speed].command = MavCmd::MAV_CMD_DO_SET_SERVO);
    up.uploads.set_onboard(servo.clone());
    assert_eq!(
        verified(&up).await["result"],
        matched(),
        "the same unknown command"
    );
    let mut moved = servo.clone();
    moved[speed].frame = MavFrame::MAV_FRAME_GLOBAL;
    differs_at(&up, moved, speed, "unknown command frame 2 to 0").await;

    // A recorded altitude that is not a number against a read 0.
    assert_eq!(servo[rtl].z, 0.0);
    wire[rtl]["z"] = Value::Null;
    up.rewrite_wire(id, &wire).await;
    differs_at(&up, servo, rtl, "z null, read 0").await;

    let up = px4().await;
    uploaded(&up, rich(Firmware::Px4)).await;
    let mut items = up.uploads.onboard();
    let speed = seq_of(&items, CHANGE_SPEED);
    assert_eq!(items[speed].frame, MavFrame::MAV_FRAME_MISSION);
    items[speed].frame = MavFrame::MAV_FRAME_GLOBAL;
    differs_at(&up, items, speed, "PX4 coordinate-less frame 2 to 0").await;
}

/// V7.
#[tokio::test]
async fn verify_baseline_skips_untouched_failures() {
    let up = UploadRig::ardupilot().await;
    let a = uploaded(&up, hop()).await;
    up.uploads.edit_onboard(|items| real_home(items));
    assert_eq!(verified(&up).await["result"], matched());

    let key = up.save(hop()).await;
    up.uploads.fail_sends([MissionError::Rejected {
        result: MavMissionResult::MAV_MISSION_NO_SPACE,
        onboard: Onboard::Untouched,
    }]);
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 502, "{body}");

    let body = verified(&up).await;
    assert_eq!(body["result"], matched(), "{body}");
    assert_eq!(
        body["upload"]["id"], a["id"],
        "untouched B is skipped: {body}"
    );
    let records = up.records().await;
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(records[0]["last_verify"].is_null(), "{records:?}");
    assert_eq!(
        records[1]["last_verify"]["result"],
        matched(),
        "{records:?}"
    );
    let a_verified = records[1]["last_verify"].clone();

    let key = up.save(moved_hop()).await;
    up.uploads.fail_sends([MissionError::NoResponse {
        onboard: Onboard::Unknown,
    }]);
    let (status, c) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 504, "{c}");
    let c = up.records().await[0].clone();

    let body = verified(&up).await;
    assert_eq!(body["upload"]["id"], c["id"], "C may be on board: {body}");
    assert_eq!(
        body["result"]["state"], "differs",
        "the vehicle holds A: {body}"
    );
    let records = up.records().await;
    assert_eq!(records[0]["last_verify"]["result"], body["result"]);
    assert!(records[1]["last_verify"].is_null(), "B: {records:?}");
    assert_eq!(records[2]["last_verify"], a_verified, "A keeps its own");

    up.uploads.fail_sends([MissionError::NoResponse {
        onboard: Onboard::Unknown,
    }]);
    let (status, _) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 504);
    up.execute(
        "UPDATE mission_uploads SET outcome = 'interrupted', failure_json = NULL, \
         finished_at_ms = NULL WHERE id = (SELECT MAX(id) FROM mission_uploads)",
    )
    .await;
    let d = up.records().await[0].clone();
    assert_eq!(d["outcome"]["state"], "interrupted");

    let body = verified(&up).await;
    assert_eq!(body["upload"]["id"], d["id"], "interrupted D: {body}");
    assert_eq!(body["result"]["state"], "differs", "{body}");
}

/// V8.
#[tokio::test]
async fn verify_firmware_change_differs() {
    let up = UploadRig::ardupilot().await;
    uploaded(&up, hop()).await;
    up.uploads.edit_onboard(|items| real_home(items));
    {
        let mut board = up.rig.lock();
        board.firmware = Firmware::Px4;
        board.version = Some(version(1, 18, 0));
    }

    let body = verified(&up).await;

    assert_eq!(body["result"], differs(0), "{body}");
}

/// V9.
#[tokio::test]
async fn verify_shares_the_upload_slot() {
    let up = Arc::new(UploadRig::ardupilot().await);
    let key = up.save(hop()).await;

    up.uploads.hold_sends();
    let upload = tokio::spawn({
        let up = Arc::clone(&up);
        let body = request(&key, 1);
        async move { up.upload(&body).await }
    });
    up.uploads.reached(1).await;
    let states = up.uploads.states_read();

    let (status, body) = up.verify().await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "mission_busy");
    assert_eq!(up.uploads.downloads(), 0, "nothing read");
    assert_eq!(
        up.uploads.states_read(),
        states,
        "the vehicle was not asked"
    );

    up.uploads.release_sends();
    let (status, body) = upload.await.unwrap();
    assert_eq!(status, 200, "{body}");

    up.uploads.hold_downloads();
    let verify = tokio::spawn({
        let up = Arc::clone(&up);
        async move { up.verify().await }
    });
    up.uploads.downloads_reached(1).await;
    let sends = up.uploads.logical().len();

    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "mission_busy");
    assert_eq!(up.uploads.logical().len(), sends, "nothing sent");
    let (status, body) = up.verify().await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "mission_busy");
    assert_eq!(up.uploads.downloads(), 1, "one read");

    up.uploads.release_downloads();
    let (status, body) = verify.await.unwrap();
    assert_eq!(status, 200, "{body}");
}

/// V10.
#[tokio::test]
async fn verify_read_failure_keeps_last_verify() {
    let up = UploadRig::ardupilot().await;
    uploaded(&up, hop()).await;
    up.uploads.edit_onboard(|items| real_home(items));
    assert_eq!(verified(&up).await["result"], matched());
    let kept = up.records().await[0]["last_verify"].clone();
    assert!(!kept.is_null());

    let cases = [
        (MissionError::Busy, 409, "mission_busy"),
        (
            MissionError::NoResponse {
                onboard: Onboard::Untouched,
            },
            504,
            "mission_no_response",
        ),
        (
            MissionError::Rejected {
                result: MavMissionResult::MAV_MISSION_ERROR,
                onboard: Onboard::Untouched,
            },
            502,
            "mission_rejected",
        ),
        (
            MissionError::LinkUnavailable {
                reason: LinkUnavailable::NoRoute,
                onboard: Onboard::Untouched,
            },
            503,
            "link_down",
        ),
    ];
    for (fault, want_status, want_code) in cases {
        up.uploads.fail_downloads([fault]);
        let (status, body) = up.verify().await;
        assert_eq!(status, want_status, "{want_code}: {body}");
        assert_eq!(refusal(&body).0, want_code, "{body}");
        assert!(body["params"]["onboard"].is_null(), "{body}");
        if want_code == "mission_rejected" {
            let params = body["params"].as_object().expect("params");
            assert_eq!(params.keys().collect::<Vec<_>>(), ["result"], "{body}");
        }
        let records = up.records().await;
        assert_eq!(records[0]["last_verify"], kept, "{want_code}");
    }
    assert_eq!(
        up.audits(VERIFY_AUDIT).await.len(),
        1,
        "only the finished read"
    );
}

/// V11.
#[tokio::test]
async fn verify_decode_failure_still_compares() {
    let up = UploadRig::ardupilot().await;
    uploaded(&up, hop()).await;
    up.uploads.edit_onboard(|items| {
        real_home(items);
        items[0].frame = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT;
    });
    let body = verified(&up).await;
    assert_eq!(body["result"], matched(), "{body}");
    assert!(body["read"]["items"].is_null(), "{body}");
    assert_eq!(body["read"]["decode_error"], "codec_bad_home", "{body}");
    assert!(
        same_items(&body["read"]["wire"], &up.uploads.onboard()),
        "{body}"
    );

    let up = px4().await;
    uploaded(&up, hop()).await;
    up.rig.lock().version = Some(version(1, 17, 0));
    let body = verified(&up).await;
    assert_eq!(body["result"], matched(), "{body}");
    assert!(body["read"]["items"].is_null(), "{body}");
    assert_eq!(body["read"]["decode_error"], "codec_unverified", "{body}");
}

/// V12.
#[tokio::test]
async fn verify_record_write_failure_answers_verdict() {
    let up = UploadRig::ardupilot().await;
    uploaded(&up, hop()).await;
    up.uploads.edit_onboard(|items| real_home(items));
    assert_eq!(verified(&up).await["result"], matched());
    let kept = up.records().await[0]["last_verify"].clone();
    assert!(!kept.is_null());
    up.execute(
        "CREATE TRIGGER trap BEFORE UPDATE ON mission_uploads \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    )
    .await;
    let w0 = seq_of(&up.uploads.onboard(), WAYPOINT);
    up.uploads.edit_onboard(|items| items[w0].x += FIFTY_M_E7);

    let body = verified(&up).await;

    assert_eq!(body["result"], differs(w0), "{body}");
    assert_eq!(body["recorded"], false, "{body}");
    assert_eq!(up.records().await[0]["last_verify"], kept);
    assert_eq!(up.audits(VERIFY_AUDIT).await.len(), 1);
}

/// V13.
#[tokio::test]
async fn verify_allowed_in_flight() {
    let up = UploadRig::ardupilot().await;
    uploaded(&up, hop()).await;
    up.uploads.edit_onboard(|items| real_home(items));
    up.uploads.set_airborne(Airborne::Yes);

    let body = verified(&up).await;

    assert_eq!(body["result"], matched(), "{body}");
    assert_eq!(up.uploads.downloads(), 1);
}

/// V14.
#[tokio::test]
async fn verify_unreadable_baseline_is_storage_unavailable() {
    let cases = [
        ("UPDATE mission_uploads SET record_json = '{'", None),
        (
            "UPDATE mission_uploads SET last_verify_json = '{'",
            Some("{".to_owned()),
        ),
    ];
    for (corrupt, last_verify) in cases {
        let up = UploadRig::ardupilot().await;
        uploaded(&up, hop()).await;
        up.execute(corrupt).await;

        let (status, body) = up.verify().await;

        assert_eq!(status, 503, "{corrupt}: {body}");
        assert_eq!(refusal(&body).0, "storage_unavailable", "{body}");
        assert_eq!(up.uploads.downloads(), 0, "{corrupt}: nothing read");
        assert!(up.audits(VERIFY_AUDIT).await.is_empty(), "{corrupt}");
        assert_eq!(
            up.texts("SELECT last_verify_json FROM mission_uploads")
                .await,
            [last_verify],
            "{corrupt}: nothing written"
        );
    }
}
