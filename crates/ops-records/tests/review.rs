//! One held sortie in depth (spec REC-06..REC-10): the detail, the flown plan card, a channel's
//! series, the terrain clearance and the inefficient stretches, read from the derived cache.

mod sortie_query;

use std::sync::Arc;

use axum::http::StatusCode;
use ops_records::archive_io::FlownPlanAnswer;
use ops_records::cache::Fill;
use ops_records::clearance::{Ground, GroundSource};
use ops_records::index::SortieFile;
use record_api::archive::{Firmware, FlownPlan, MissionItem, PlanSource};
use serde_json::{Value, json};
use simi_store::Durability;
use sortie_query::{DEV_A, Gcs, sortie, utc_ms};

const S: &str = "1-20261208T100000Z";

fn t0() -> i64 {
    utc_ms(2026, 12, 8, 10, 0, 0)
}

fn utc(ms: i64) -> Value {
    json!({"t_ns": ms * 1_000_000, "domain": "gps_utc", "method": "gps", "sigma_ns": 0})
}

fn line(ms: i64, v: Value) -> String {
    let mut sample = json!({"seq": 1, "t": utc(ms), "fc_boot_ns": null});
    sample["v"] = v;
    sample.to_string() + "\n"
}

fn event(ms: i64, name: &str, detail: Value) -> String {
    let mut event = json!({"at": utc(ms), "name": name});
    event["detail"] = detail;
    event.to_string() + "\n"
}

/// Writes the files and holds the sortie, armed at `t0` for `for_ms`.
async fn hold(gcs: &Gcs, files: &[(&str, &str, String)], for_ms: i64) -> Vec<SortieFile> {
    let listed: Vec<SortieFile> = files
        .iter()
        .map(|(path, role, text)| gcs.archived(DEV_A, S, 1, path, role, text))
        .collect();
    let mut held = sortie(DEV_A, S).flown(t0(), for_ms);
    for file in &listed {
        held = held.file(file.clone());
    }
    gcs.put([held]).await;
    listed
}

async fn fill(gcs: &Gcs) {
    assert!(
        matches!(gcs.fill().await, Fill::Done { failed: 0, .. }),
        "every step derives"
    );
}

fn uri(rest: &str) -> String {
    format!("/sorties/{DEV_A}/{S}{rest}")
}

/// A flight north from (37.5, 127.0): `n` samples a second apart, climbing to 20 m and back down.
fn flight(n: i64) -> String {
    (0..n)
        .map(|i| {
            let alt = (i.min(n - 1 - i) as f64 * 4.0).min(20.0);
            line(
                t0() + i * 1000,
                json!({"lat": 37.5 + i as f64 * 0.00005, "lon": 127.0, "alt_rel_m": alt}),
            )
        })
        .collect()
}

fn source(id: &str) -> Arc<GroundSource> {
    Arc::new(GroundSource {
        id: id.to_owned(),
        name: id.to_owned(),
        resolution_m: Some(30.0),
        attribution: "test".to_owned(),
    })
}

fn flat(height: f64, id: &str) -> sortie_query::GroundAt {
    let source = source(id);
    Arc::new(move |_, _| Ground::Known {
        amsl_m: height,
        source: Arc::clone(&source),
    })
}

#[tokio::test]
async fn the_detail_states_what_the_vehicle_files_say_once_derived() {
    let gcs = Gcs::reviewing().await;
    let epoch: i64 = 1_765_180_000_000_000_000;
    let boot_line = |boot_ms: i64, v: Value| {
        json!({"t": {"t_ns": boot_ms * 1_000_000, "domain": "fc_boot"}, "fc_boot_ns": boot_ms * 1_000_000, "v": v})
            .to_string()
            + "\n"
    };
    let events = [
        event(t0() + 3000, "mission.item_reached", json!({"seq": 1})),
        event(t0() + 4000, "mission.item_reached", json!({"seq": 1})),
        event(
            t0() + 1000,
            "fc.mode_changed",
            json!({"previous": "loiter", "current": "auto_mission"}),
        ),
        event(
            t0() + 2000,
            "fc.command_ack",
            json!({"command_name": "ARM", "result": "DENIED"}),
        ),
    ]
    .concat();
    let files = hold(
        &gcs,
        &[
            ("events.jsonl", "events", events),
            (
                "channels/index.json",
                "channel_index",
                json!({"window": {"fc_boot_epoch_ns": epoch}}).to_string(),
            ),
            (
                "channels/vehicle.position.jsonl",
                "channel",
                boot_line(5000, json!({"lat": 37.5, "lon": 127.0, "alt_rel_m": 3})),
            ),
        ],
        60_000,
    )
    .await;

    let before = gcs.ok(&uri("")).await;
    assert_eq!(before["facts"]["state"], "not_ready", "{before}");
    assert_eq!(before["files"].as_array().unwrap().len(), 3);

    fill(&gcs).await;
    let detail = gcs.ok(&uri("")).await;
    let facts = &detail["facts"];
    assert_eq!(facts["state"], "ready", "{detail}");
    assert_eq!(facts["channel_state"], "present");
    assert_eq!(facts["flew_mission"], true);
    assert_eq!(
        facts["reaches"],
        json!([{"at_ms": t0() + 3000, "seq": 1}]),
        "a repeated reach is one arrival"
    );
    let labels: Vec<&str> = facts["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels,
        ["loiter → auto_mission", "ARM: DENIED"],
        "in time order"
    );
    assert_eq!(facts["events"][1]["error_code"], "DENIED");
    assert_eq!(
        detail["files"][0],
        json!({"path": files[1].path, "role": "channel_index", "bytes": files[1].bytes}),
        "files in path order"
    );

    let channel = gcs.ok(&uri("/channels/position")).await;
    assert_eq!(
        channel["series"]["samples"][0]["t_ms"],
        epoch / 1_000_000 + 5000,
        "an FC boot stamp is placed by the window's boot epoch"
    );
}

#[tokio::test]
async fn the_gcs_events_are_those_of_the_flight_window() {
    let gcs = Gcs::reviewing().await;
    hold(&gcs, &[], 60_000).await;
    let (inside, before, after) = (t0() + 1000, t0() - 1, t0() + 60_001);
    gcs.store
        .write(Durability::Normal, move |tx| {
            for (at, sysid) in [(inside, 1), (before, 1), (after, 1), (inside, 2)] {
                tx.execute(
                    "INSERT INTO gcs_events (at_wall, at_mono, sysid, kind, params_json)
                     VALUES (?1, 0, ?2, 'mode_changed', '{\"mode\":\"RTL\"}')",
                    simi_store::rusqlite::params![at, sysid],
                )?;
            }
            Ok::<_, simi_store::StoreError>(())
        })
        .await
        .unwrap();
    let detail = gcs.ok(&uri("")).await;
    assert_eq!(
        detail["gcs_events"],
        json!({"state": "listed", "events": [
            {"at_ms": inside, "kind": "mode_changed", "origin": "real", "params": {"mode": "RTL"}}
        ]})
    );

    gcs.put([sortie(DEV_A, "2-20261208T100000Z")]).await;
    let unbounded = gcs
        .ok(&format!("/sorties/{DEV_A}/2-20261208T100000Z"))
        .await;
    assert_eq!(unbounded["gcs_events"]["state"], "no_window");
}

#[tokio::test]
async fn a_channel_is_thinned_and_says_by_how_much() {
    let gcs = Gcs::reviewing().await;
    let text: String = (0..2500)
        .map(|i| line(t0() + i, json!({"lat": 37.5, "lon": 127.0, "alt_rel_m": i})))
        .collect();
    hold(
        &gcs,
        &[("channels/vehicle.position.jsonl", "channel", text)],
        60_000,
    )
    .await;
    assert_eq!(
        gcs.ok(&uri("/channels/position")).await["state"],
        "not_ready"
    );
    fill(&gcs).await;

    let thinned = gcs.ok(&uri("/channels/position?max_points=1000")).await;
    assert_eq!(thinned["state"], "ready");
    assert_eq!(
        (thinned["total"].as_u64(), thinned["stride"].as_u64()),
        (Some(2500), Some(3))
    );
    let samples = thinned["series"]["samples"].as_array().unwrap();
    assert_eq!(thinned["series"]["name"], "position");
    assert_eq!(samples.len(), 834);
    assert_eq!(samples[1]["alt_rel_m"], 3.0);
    assert_eq!(
        gcs.ok(&uri("/channels/position")).await["stride"],
        2,
        "1500 by default"
    );
    assert_eq!(gcs.ok(&uri("/channels/battery")).await["state"], "not_held");

    for bad in [
        "/channels/position?max_points=0",
        "/channels/position?max_points=20001",
        "/channels/tlog",
    ] {
        let (status, body) = gcs.get(&uri(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    let (status, _) = gcs
        .get(&format!(
            "/sorties/{DEV_A}/9-20261208T100000Z/channels/position"
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

fn item(seq: u16, command: u16, lat: f64, lon: f64) -> MissionItem {
    MissionItem {
        seq,
        frame: 3,
        command,
        current: 0,
        autocontinue: 1,
        param1: 0.0,
        param2: 0.0,
        param3: 0.0,
        param4: 0.0,
        x: (lat * 1e7).round() as i32,
        y: (lon * 1e7).round() as i32,
        z: 20.0,
        mission_type: 0,
    }
}

fn north_plan() -> FlownPlan {
    FlownPlan {
        firmware: Firmware::Ardupilot,
        uploaded_at_ms: t0() - 60_000,
        source: Some(PlanSource {
            library_key: "north-line".to_owned(),
            revision: 3,
        }),
        items: vec![
            item(0, 16, 37.5, 127.0),
            item(1, 22, 0.0, 0.0),
            item(2, 16, 37.5045, 127.0),
            item(3, 20, 0.0, 0.0),
        ],
    }
}

#[tokio::test]
async fn the_plan_card_names_its_library_revision_and_progress() {
    let gcs = Gcs::reviewing().await;
    let events = [
        event(
            t0() + 500,
            "fc.mode_changed",
            json!({"previous": "loiter", "current": "auto_mission"}),
        ),
        event(t0() + 30_000, "mission.item_reached", json!({"seq": 2})),
    ]
    .concat();
    hold(&gcs, &[("events.jsonl", "events", events)], 60_000).await;

    assert_eq!(
        gcs.ok(&uri("/flown-plan")).await,
        json!({"state": "unavailable"})
    );
    *gcs.plans.0.lock().unwrap() = FlownPlanAnswer::NoPlan;
    assert_eq!(
        gcs.ok(&uri("/flown-plan")).await,
        json!({"state": "no_plan"})
    );

    *gcs.plans.0.lock().unwrap() = FlownPlanAnswer::Flown(north_plan());
    let before = gcs.ok(&uri("/flown-plan")).await;
    assert_eq!(before["progress"]["state"], "not_ready", "{before}");
    fill(&gcs).await;
    let card = gcs.ok(&uri("/flown-plan")).await;
    assert_eq!(card["state"], "flown", "{card}");
    assert_eq!(card["firmware"], "ardupilot");
    assert_eq!(
        card["source"],
        json!({"mission_key": "north-line", "revision": 3})
    );
    assert_eq!(card["in_library"], true);
    assert!(
        card["upload_id"].is_null(),
        "a port without upload records names none: {card}"
    );
    assert_eq!(card["items"].as_array().unwrap().len(), 4);
    assert_eq!(
        card["progress"],
        json!({"state": "counted", "item_count": 3, "reachable_item_count": 3, "reach_count": 1,
               "final_return_executed": false})
    );
}

#[tokio::test]
async fn a_sortie_that_never_ran_a_mission_flew_no_plan() {
    let gcs = Gcs::reviewing().await;
    let status: String = (0..3)
        .map(|i| line(t0() + i * 1000, json!({"armed": true, "mode": "guided"})))
        .collect();
    hold(
        &gcs,
        &[("channels/vehicle.status.jsonl", "channel", status)],
        60_000,
    )
    .await;
    *gcs.plans.0.lock().unwrap() = FlownPlanAnswer::Flown(north_plan());
    fill(&gcs).await;
    assert_eq!(
        gcs.ok(&uri("/flown-plan")).await,
        json!({"state": "no_plan"}),
        "the last upload before arm may be days old"
    );
    assert_eq!(gcs.ok(&uri("")).await["facts"]["flew_mission"], false);
}

#[tokio::test]
async fn the_clearance_reads_the_track_against_the_terrain() {
    let gcs = Gcs::reviewing().await;
    hold(
        &gcs,
        &[("channels/vehicle.position.jsonl", "channel", flight(20))],
        60_000,
    )
    .await;
    gcs.terrain.set("glo30", flat(100.0, "copernicus_glo30"));
    assert_eq!(
        gcs.ok(&uri("/terrain-clearance")).await["state"],
        "not_ready"
    );
    fill(&gcs).await;

    let answer = gcs.ok(&uri("/terrain-clearance?cells=4")).await;
    assert_eq!(answer["state"], "ok", "{answer}");
    assert_eq!(answer["arm_elevation_m"], 100.0);
    assert_eq!(answer["samples"].as_array().unwrap().len(), 20);
    assert_eq!(answer["samples"][5]["clearance_m"], 20.0);
    assert_eq!(
        answer["samples"][0]["airborne"], false,
        "before the first climb"
    );
    assert_eq!(answer["min_clearance_m"], 4.0, "airborne samples only");
    assert_eq!(answer["covered_ratio"], 1.0);
    assert_eq!(answer["clearance_uncertainty_m"], 15.0, "half of 30 m");
    assert_eq!(answer["sources"][0]["id"], "copernicus_glo30");
    assert_eq!(answer["vertical_datum"], "egm2008");
    assert_eq!(answer["grid"]["state"], "ok");
    assert_eq!(answer["grid"]["elevations"].as_array().unwrap().len(), 16);

    for bad in ["?cells=1", "?cells=193"] {
        let (status, _) = gcs.get(&uri(&format!("/terrain-clearance{bad}"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn a_kept_clearance_is_read_again_only_when_its_sources_change() {
    let gcs = Gcs::reviewing().await;
    hold(
        &gcs,
        &[("channels/vehicle.position.jsonl", "channel", flight(10))],
        60_000,
    )
    .await;
    fill(&gcs).await;

    gcs.terrain.set("glo30", Arc::new(|_, _| Ground::Offline));
    assert_eq!(
        gcs.ok(&uri("/terrain-clearance")).await["state"],
        "terrain_offline"
    );
    gcs.terrain.set("glo30", flat(50.0, "copernicus_glo30"));
    assert_eq!(
        gcs.ok(&uri("/terrain-clearance")).await["state"],
        "ok",
        "an offline answer is never kept"
    );
    let reads = gcs.terrain.reads();
    assert_eq!(
        gcs.ok(&uri("/terrain-clearance")).await["arm_elevation_m"],
        50.0
    );
    assert_eq!(gcs.terrain.reads(), reads, "the kept answer is served");

    gcs.terrain
        .set("package-1+glo30", flat(70.0, "world_package_dsm"));
    let fresh = gcs.ok(&uri("/terrain-clearance")).await;
    assert_eq!(
        fresh["arm_elevation_m"], 70.0,
        "a new world package answers first"
    );
    assert_eq!(gcs.terrain.reads(), reads + 1);
}

#[tokio::test]
async fn the_clearance_says_why_it_has_no_profile() {
    let gcs = Gcs::reviewing().await;
    let no_fix: String = (0..3)
        .map(|i| line(t0() + i, json!({"lat": null, "lon": null, "alt_rel_m": 5})))
        .collect();
    hold(
        &gcs,
        &[("channels/vehicle.position.jsonl", "channel", no_fix)],
        60_000,
    )
    .await;
    fill(&gcs).await;
    assert_eq!(
        gcs.ok(&uri("/terrain-clearance")).await["state"],
        "track_no_position"
    );

    let gcs = Gcs::reviewing().await;
    hold(
        &gcs,
        &[("channels/vehicle.position.jsonl", "channel", flight(10))],
        60_000,
    )
    .await;
    fill(&gcs).await;
    assert_eq!(
        gcs.ok(&uri("/terrain-clearance")).await["state"],
        "terrain_no_coverage"
    );
    gcs.terrain
        .set("glo30", Arc::new(|_, _| Ground::Unreadable));
    assert_eq!(
        gcs.ok(&uri("/terrain-clearance")).await["state"],
        "terrain_unreadable"
    );
    gcs.terrain.set("glo30", flat(10.0, "copernicus_glo30"));
    *gcs.terrain.standing.lock().unwrap() = Arc::new(|_, _| Ground::Missing);
    assert_eq!(
        gcs.ok(&uri("/terrain-clearance")).await["state"],
        "arm_elevation_unknown",
        "every altitude is relative to the arm point"
    );
    gcs.terrain.set("other", flat(10.0, "copernicus_glo30"));
    *gcs.terrain.too_large.lock().unwrap() = true;
    assert_eq!(
        gcs.ok(&uri("/terrain-clearance")).await["state"],
        "area_too_large"
    );
}

#[tokio::test]
async fn the_inefficiency_lists_stretches_as_facts() {
    let gcs = Gcs::reviewing().await;
    let mut position = String::new();
    let mut velocity = String::new();
    for i in 0..80 {
        let at = t0() + i * 1000;
        let lat = 37.5 + (i.min(40) as f64) * 0.00005;
        let alt = if (5..75).contains(&i) { 20.0 } else { 0.0 };
        position += &line(at, json!({"lat": lat, "lon": 127.0, "alt_rel_m": alt}));
        let speed = if i >= 40 { 0.1 } else { 5.5 };
        velocity += &line(at, json!({"vn": speed, "ve": 0.0}));
    }
    hold(
        &gcs,
        &[
            ("channels/vehicle.position.jsonl", "channel", position),
            ("channels/vehicle.velocity.jsonl", "channel", velocity),
        ],
        80_000,
    )
    .await;
    assert_eq!(gcs.ok(&uri("/inefficiency")).await["state"], "not_ready");
    fill(&gcs).await;

    let answer = gcs.ok(&uri("/inefficiency")).await;
    assert_eq!(answer["state"], "ready", "{answer}");
    assert_eq!(answer["sample_count"], 80);
    assert_eq!(answer["route_check"], "plan_unavailable");
    assert_eq!(answer["planned_distance_m"], Value::Null);
    let segments = answer["segments"].as_array().unwrap();
    assert_eq!(segments.len(), 1, "{answer}");
    assert_eq!(segments[0]["segment_id"], "hover-1");
    assert_eq!(segments[0]["kind"], "hover");
    assert_eq!(segments[0]["started_at_ms"], t0() + 40_000);
    assert_eq!(segments[0]["planned_hold"], Value::Null);

    *gcs.plans.0.lock().unwrap() = FlownPlanAnswer::NoPlan;
    assert_eq!(
        gcs.ok(&uri("/inefficiency")).await["route_check"],
        "no_plan"
    );
}

#[tokio::test]
async fn review_routes_refuse_a_sortie_not_held() {
    let gcs = Gcs::reviewing().await;
    for rest in [
        "/flown-plan",
        "/terrain-clearance",
        "/inefficiency",
        "/channels/status",
    ] {
        let (status, body) = gcs.get(&uri(rest)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{rest}: {body}");
        assert_eq!(body["code"], "sortie_not_held");
    }
}
