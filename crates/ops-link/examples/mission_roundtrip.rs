//! Uploads one mission or fence case through the link manager, downloads it again, and prints a
//! JSON line with the planned items, the decoded items and the raw items read. The SITL scenario
//! `parity/e2e/scenarios/mission_roundtrip_wire.py` compares that line with what an independent
//! observer reads from the vehicle. `clear` clears the mission and the fence.
//!
//!     cargo run -p ops-link --example mission_roundtrip -- 127.0.0.1 5760 1 core
//!
//! Cases: core, flow, loiter, roi_yaw, fence, clear.

use std::num::NonZeroU16;
use std::process::ExitCode;
use std::time::Duration;

use ops_api::{
    Host, LinkControl, LinkEndpoint, LinkOrigin, LinkRole, LinkSpec, MissionError, Sysid,
};
use ops_link::{LinkManager, ManagerConfig, MemorySigningTimestamps, StreamRates};
use serde_json::{Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MISSION_ITEM_INT_DATA, MavCmd, MavFrame};
use simi_mavlink::{CodecError, FenceKind, FencePolygon, MissionKind, Vertex, WireItem};

/// The SITL stacks' home (parity/sitl/stacks/ardupilot.toml, px4.toml), degrees × 1e7.
const HOME: (i32, i32) = (346_111_954, 1_272_059_363);
const READY_S: u64 = 60;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [host, port, sysid, case] = args.as_slice() else {
        eprintln!("usage: mission_roundtrip <host> <port> <sysid> <case>");
        return ExitCode::FAILURE;
    };
    let host = Host::new(host).expect("host");
    let port: NonZeroU16 = port.parse().expect("port");
    let sysid = sysid.parse().ok().and_then(Sysid::new).expect("sysid");

    let manager = LinkManager::spawn(ManagerConfig {
        stream_rates: StreamRates::DEFAULT,
        discovery: None,
        signing: Default::default(),
        signing_floors: Default::default(),
        signing_timestamps: std::sync::Arc::new(MemorySigningTimestamps::default()),
    });
    manager
        .add_link(LinkSpec {
            endpoint: LinkEndpoint::TcpClient { host, port },
            role: LinkRole::Primary,
            origin: LinkOrigin::Manual,
        })
        .await
        .expect("link added");

    let result = match case.as_str() {
        "clear" => clear(&manager, sysid).await,
        "fence" => fence(&manager, sysid).await,
        name => match mission_case(name) {
            Some(items) => mission(&manager, sysid, name, &items).await,
            None => Err(format!("unknown case {name}")),
        },
    };
    match result {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{case}: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Retries `attempt` while the vehicle is not known yet (no route, no HEARTBEAT, no
/// AUTOPILOT_VERSION). Nothing reaches the vehicle on those failures.
async fn when_ready<T, F: AsyncFnMut() -> Result<T, MissionError>>(
    mut attempt: F,
) -> Result<T, MissionError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(READY_S);
    loop {
        let result = attempt().await;
        let not_ready = matches!(
            result,
            Err(MissionError::LinkUnavailable { .. }
                | MissionError::Codec(
                    CodecError::ProfileUnresolved | CodecError::Unverified { version: None }
                ))
        );
        if !not_ready || tokio::time::Instant::now() >= deadline {
            return result;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn mission(
    manager: &LinkManager,
    sysid: Sysid,
    name: &str,
    items: &[WireItem],
) -> Result<Value, String> {
    when_ready(async || manager.upload_mission(sysid, items).await)
        .await
        .map_err(|error| format!("upload: {error:?}"))?;
    let read = manager
        .download_mission(sysid)
        .await
        .map_err(|error| format!("download: {error:?}"))?;
    let decoded = match &read.decoded {
        Ok(items) => Value::from(items.iter().map(item_json).collect::<Vec<_>>()),
        Err(error) => json!({ "error": error.code() }),
    };
    Ok(json!({
        "case": name,
        "kind": "mission",
        "logical": items.iter().map(item_json).collect::<Vec<_>>(),
        "decoded": decoded,
        "wire": read.wire.iter().map(wire_json).collect::<Vec<_>>(),
    }))
}

async fn fence(manager: &LinkManager, sysid: Sysid) -> Result<Value, String> {
    let polygons = fence_case();
    when_ready(async || manager.upload_fence(sysid, &polygons).await)
        .await
        .map_err(|error| format!("upload: {error:?}"))?;
    let read = manager
        .download_fence(sysid)
        .await
        .map_err(|error| format!("download: {error:?}"))?;
    let decoded = match &read.decoded {
        Ok(read) => Value::from(read.iter().map(polygon_json).collect::<Vec<_>>()),
        Err(error) => json!({ "error": error.code() }),
    };
    Ok(json!({
        "case": "fence",
        "kind": "fence",
        "logical": polygons.iter().map(polygon_json).collect::<Vec<_>>(),
        "decoded": decoded,
        "wire": read.wire.iter().map(wire_json).collect::<Vec<_>>(),
    }))
}

async fn clear(manager: &LinkManager, sysid: Sysid) -> Result<Value, String> {
    for kind in [MissionKind::Mission, MissionKind::Fence] {
        when_ready(async || manager.clear_mission(sysid, kind).await)
            .await
            .map_err(|error| format!("clear {kind:?}: {error:?}"))?;
    }
    Ok(json!({ "case": "clear" }))
}

fn item(command: MavCmd, frame: MavFrame, at: (i32, i32), z: f32, params: [f32; 4]) -> WireItem {
    WireItem {
        frame,
        command,
        current: 0,
        autocontinue: 1,
        params,
        x: at.0,
        y: at.1,
        z,
    }
}

/// The old GCS's SITL round trip cases (dx-sky_gcs tests/e2e/mission_roundtrip_wire.py).
#[expect(
    deprecated,
    reason = "the old cases use DO_SET_ROI, which ArduPilot still takes"
)]
fn mission_case(name: &str) -> Option<Vec<WireItem>> {
    use MavCmd::*;
    let relative = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT;
    let mission = MavFrame::MAV_FRAME_MISSION;
    let (lat, lon) = HOME;
    let none = (0, 0);
    let items = match name {
        "core" => vec![
            item(
                MAV_CMD_NAV_TAKEOFF,
                relative,
                (lat, lon),
                15.0,
                [15.0, 0.0, 0.0, 0.0],
            ),
            item(
                MAV_CMD_NAV_WAYPOINT,
                relative,
                (lat + 10_000, lon),
                30.0,
                [0.0; 4],
            ),
            item(
                MAV_CMD_NAV_WAYPOINT,
                relative,
                (lat + 20_000, lon + 10_000),
                30.0,
                [0.0; 4],
            ),
            item(
                MAV_CMD_DO_CHANGE_SPEED,
                mission,
                none,
                0.0,
                [1.0, 5.0, -1.0, 0.0],
            ),
            item(MAV_CMD_NAV_RETURN_TO_LAUNCH, mission, none, 0.0, [0.0; 4]),
        ],
        "flow" => vec![
            item(
                MAV_CMD_NAV_WAYPOINT,
                relative,
                (lat + 10_000, lon),
                30.0,
                [0.0; 4],
            ),
            item(
                MAV_CMD_NAV_WAYPOINT,
                relative,
                (lat + 20_000, lon),
                30.0,
                [0.0; 4],
            ),
            item(MAV_CMD_DO_JUMP, mission, none, 0.0, [0.0, 2.0, 0.0, 0.0]),
        ],
        "loiter" => vec![
            item(
                MAV_CMD_NAV_WAYPOINT,
                relative,
                (lat + 10_000, lon),
                30.0,
                [0.0; 4],
            ),
            item(
                MAV_CMD_NAV_LOITER_TIME,
                relative,
                (lat + 12_000, lon),
                30.0,
                [5.0, 0.0, 30.0, 1.0],
            ),
        ],
        "roi_yaw" => vec![
            item(
                MAV_CMD_NAV_WAYPOINT,
                relative,
                (lat + 10_000, lon),
                30.0,
                [0.0; 4],
            ),
            item(
                MAV_CMD_CONDITION_YAW,
                mission,
                none,
                0.0,
                [90.0, 10.0, 1.0, 0.0],
            ),
            item(
                MAV_CMD_DO_SET_ROI,
                mission,
                (lat + 15_000, lon),
                20.0,
                [3.0, 0.0, 0.0, 0.0],
            ),
        ],
        _ => return None,
    };
    Some(items)
}

fn fence_case() -> Vec<FencePolygon> {
    let (lat, lon) = HOME;
    let polygon = |kind, half: i32, offset: i32| FencePolygon {
        kind,
        vertices: [(-1, -1), (1, -1), (1, 1), (-1, 1)]
            .map(|(dlat, dlon)| Vertex {
                lat_e7: lat + offset + dlat * half,
                lon_e7: lon + dlon * half,
            })
            .to_vec(),
    };
    vec![
        polygon(FenceKind::Inclusion, 30_000, 0),
        polygon(FenceKind::Exclusion, 2_000, 15_000),
    ]
}

fn item_json(item: &WireItem) -> Value {
    json!({
        "frame": item.frame as u8,
        "command": item.command as u16,
        "current": item.current,
        "autocontinue": item.autocontinue,
        "params": item.params.map(param_json),
        "x": item.x,
        "y": item.y,
        "z": item.z,
    })
}

fn wire_json(item: &MISSION_ITEM_INT_DATA) -> Value {
    let mut value = item_json(&WireItem::from_wire(item));
    value["seq"] = item.seq.into();
    value
}

/// JSON has no NaN; a NaN param ("not set") prints as null.
fn param_json(value: f32) -> Value {
    if value.is_nan() {
        Value::Null
    } else {
        Value::from(value)
    }
}

fn polygon_json(polygon: &FencePolygon) -> Value {
    json!({
        "inclusion": polygon.kind == FenceKind::Inclusion,
        "vertices": polygon.vertices.iter().map(|v| [v.lat_e7, v.lon_e7]).collect::<Vec<_>>(),
    })
}
