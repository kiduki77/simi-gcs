//! The link API on the real binary, against a fake vehicle on a local TCP port.

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::{Server, call, eventually, first_admin, json, login, start};
use serde_json::{Value, json};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    HEARTBEAT_DATA, MavAutopilot, MavMessage, MavModeFlag, MavType,
};

/// An ArduCopter that accepts one TCP connection and sends its HEARTBEAT every 200 ms until
/// dropped, or until told to go quiet, after which it keeps the connection open and silent. It
/// reads and discards what the GCS sends.
struct FakeVehicle {
    port: u16,
    stop: Arc<AtomicBool>,
    quiet: Arc<AtomicBool>,
}

impl FakeVehicle {
    fn start(sysid: u8, armed: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let quiet = Arc::new(AtomicBool::new(false));
        let (running, silent) = (stop.clone(), quiet.clone());
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = stream.try_clone().unwrap();
            std::thread::spawn(move || {
                let mut sink = [0u8; 1024];
                while reader.read(&mut sink).is_ok_and(|n| n > 0) {}
            });
            let base_mode = if armed {
                MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED
            } else {
                MavModeFlag::empty()
            };
            let heartbeat = MavMessage::HEARTBEAT(HEARTBEAT_DATA {
                autopilot: MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
                mavtype: MavType::MAV_TYPE_QUADROTOR,
                base_mode,
                ..HEARTBEAT_DATA::DEFAULT
            });
            let header = MavHeader {
                system_id: u32::from(sysid),
                component_id: 1,
                sequence: 0,
            };
            while !running.load(Ordering::Relaxed) {
                if !silent.load(Ordering::Relaxed) {
                    let mut bytes = Vec::new();
                    simi_mavlink::mavlink::write_v2_msg(&mut bytes, header, &heartbeat).unwrap();
                    if stream.write_all(&bytes).is_err() {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        Self { port, stop, quiet }
    }

    fn go_quiet(&self) {
        self.quiet.store(true, Ordering::Relaxed);
    }
}

impl Drop for FakeVehicle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn links(server: &Server, cookie: &str) -> Value {
    let reply = call(server, "GET", "/api/ops/v1/links", Some(cookie), "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    json(&reply)
}

fn tcp_link(port: u16) -> String {
    json!({ "endpoint": { "transport": "tcp_client", "host": "127.0.0.1", "port": port } })
        .to_string()
}

#[test]
fn links_survive_restart_and_removing_a_sole_route_asks_for_the_vehicle_name() {
    let root = tempfile::tempdir().unwrap();
    let vehicle = FakeVehicle::start(11, true);
    let first_port = vehicle.port;
    let (link_id, endpoint) = {
        let server = start(root.path());
        let cookie = first_admin(&server, root.path());

        assert_eq!(
            call(
                &server,
                "POST",
                "/api/ops/v1/links",
                None,
                &tcp_link(vehicle.port)
            )
            .status,
            401
        );
        let added = call(
            &server,
            "POST",
            "/api/ops/v1/links",
            Some(&cookie),
            &tcp_link(vehicle.port),
        );
        assert_eq!(added.status, 201, "{}", added.body);
        let added = json(&added);
        assert_eq!(added["role"], "primary");
        assert_eq!(added["origin"], "manual");

        let duplicate = call(
            &server,
            "POST",
            "/api/ops/v1/links",
            Some(&cookie),
            &tcp_link(vehicle.port),
        );
        assert_eq!(duplicate.status, 409);
        assert_eq!(json(&duplicate)["code"], "duplicate_link");

        let listen_outside = json!({ "endpoint": { "transport": "udp_listen", "address": "127.0.0.1", "port": 14550 } });
        let refused = call(
            &server,
            "POST",
            "/api/ops/v1/links",
            Some(&cookie),
            &listen_outside.to_string(),
        );
        assert_eq!(refused.status, 422);
        assert_eq!(json(&refused)["code"], "invalid_link_endpoint");
        assert_eq!(json(&refused)["params"]["field"], "port");

        let long_host = json!({ "endpoint": { "transport": "tcp_client", "host": "a".repeat(254), "port": 5760 } });
        let refused = call(
            &server,
            "POST",
            "/api/ops/v1/links",
            Some(&cookie),
            &long_host.to_string(),
        );
        assert_eq!(refused.status, 422);
        assert_eq!(json(&refused)["params"]["field"], "host");

        eventually("the vehicle is heard on the link", || {
            links(&server, &cookie)["links"][0]["vehicles"] == json!([11])
        });
        let view = links(&server, &cookie);
        assert_eq!(view["links"][0]["phase"]["state"], "alive");
        assert_eq!(view["vehicles"][0]["sysid"], 11);
        assert_eq!(view["vehicles"][0]["identity"]["state"], "ok");
        assert_eq!(view["links"][0]["restricted"], json!([]));
        assert_eq!(view["links"][0]["signing"], Value::Null);
        (added["id"].as_u64().unwrap(), added["endpoint"].clone())
    };

    let server = start(root.path());
    let cookie = login(&server);
    let view = links(&server, &cookie);
    assert_eq!(view["links"].as_array().unwrap().len(), 1, "{view}");
    assert_eq!(
        view["links"][0]["endpoint"], endpoint,
        "the same link came back"
    );
    let link_id = view["links"][0]["id"].as_u64().unwrap_or(link_id);
    drop(vehicle);
    let vehicle = FakeVehicle::start(11, true);
    let moved = json!({ "endpoint": { "transport": "tcp_client", "host": "127.0.0.1", "port": vehicle.port } });
    let second = call(
        &server,
        "POST",
        "/api/ops/v1/links",
        Some(&cookie),
        &moved.to_string(),
    );
    assert_eq!(second.status, 201, "{}", second.body);
    let second_id = json(&second)["id"].as_u64().unwrap();
    eventually("the vehicle is heard on the new link", || {
        links(&server, &cookie)["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["id"] == second_id && link["vehicles"] == json!([11]))
    });

    let named = call(
        &server,
        "PATCH",
        "/api/fleet/v1/vehicles/11",
        Some(&cookie),
        r#"{"name": "Alpha"}"#,
    );
    assert_eq!(named.status, 200, "{}", named.body);
    let path = format!("/api/ops/v1/links/{second_id}");
    let asked = call(&server, "DELETE", &path, Some(&cookie), "");
    assert_eq!(asked.status, 409, "{}", asked.body);
    let asked = json(&asked);
    assert_eq!(asked["code"], "confirm_required");
    assert_eq!(
        asked["params"]["vehicle_name"], "Alpha",
        "the registry's name"
    );
    let wrong = call(
        &server,
        "DELETE",
        &format!("{path}?confirm=11"),
        Some(&cookie),
        "",
    );
    assert_eq!(wrong.status, 409, "the bare sysid no longer confirms");
    let removed = call(
        &server,
        "DELETE",
        &format!("{path}?confirm=Alpha"),
        Some(&cookie),
        "",
    );
    assert_eq!(removed.status, 204, "{}", removed.body);

    let gone = call(
        &server,
        "DELETE",
        &format!("/api/ops/v1/links/{link_id}"),
        Some(&cookie),
        "",
    );
    assert_eq!(
        gone.status, 204,
        "a link whose vehicle moved away needs no confirmation"
    );
    assert_eq!(links(&server, &cookie)["links"], json!([]));
    let unknown = call(
        &server,
        "DELETE",
        &format!("/api/ops/v1/links/{link_id}"),
        Some(&cookie),
        "",
    );
    assert_eq!(unknown.status, 404);
    assert_eq!(json(&unknown)["code"], "unknown_link");
    let db = simi_store::rusqlite::Connection::open(root.path().join("var/gcs.db")).unwrap();
    // The gate closes an audit row after the response, so wait for it
    // before the kill below can cut it off.
    eventually("the last audit row is closed", || {
        db.query_row(
            "SELECT count(*) FROM audit_events WHERE result = 'result_unknown'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
            == 0
    });
    drop(server);

    let audited: Vec<(String, String, String)> = db
        .prepare("SELECT kind, result, params_json FROM audit_events WHERE kind LIKE 'ops.link.%' ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let kinds: Vec<(&str, &str)> = audited
        .iter()
        .map(|(kind, result, _)| (kind.as_str(), result.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("ops.link.add", "accepted"),
            ("ops.link.add", "accepted"),
            ("ops.link.remove", "rejected"),
            ("ops.link.remove", "rejected"),
            ("ops.link.remove", "accepted"),
            ("ops.link.remove_sole_route", "accepted"),
            ("ops.link.remove", "accepted"),
            ("ops.link.remove", "rejected"),
        ]
    );
    let added: Value = serde_json::from_str(&audited[0].2).unwrap();
    assert_eq!(
        added["endpoint"],
        json!({ "transport": "tcp_client", "host": "127.0.0.1", "port": first_port }),
        "the add row names the endpoint"
    );
    assert_eq!(added["role"], "primary");
    let override_row: Value = serde_json::from_str(&audited[5].2).unwrap();
    assert_eq!(override_row["vehicle_name"], "Alpha");
    assert_eq!(override_row["guard_site"], "link_remove_sole_route");
}

#[test]
fn stream_rates_default_persist_and_are_admin_only_to_change() {
    let root = tempfile::tempdir().unwrap();
    {
        let server = start(root.path());
        let cookie = first_admin(&server, root.path());
        let rates = call(
            &server,
            "GET",
            "/api/ops/v1/stream-rates",
            Some(&cookie),
            "",
        );
        assert_eq!(json(&rates), json!({ "radio_hz": 4, "ip_hz": 10 }));
        let bad = call(
            &server,
            "PUT",
            "/api/ops/v1/stream-rates",
            Some(&cookie),
            r#"{"radio_hz": 0, "ip_hz": 10}"#,
        );
        assert_eq!(bad.status, 422);
        assert_eq!(json(&bad)["code"], "invalid_stream_rate");
        let set = call(
            &server,
            "PUT",
            "/api/ops/v1/stream-rates",
            Some(&cookie),
            r#"{"radio_hz": 2, "ip_hz": 8}"#,
        );
        assert_eq!(set.status, 200, "{}", set.body);
        let ports = call(
            &server,
            "GET",
            "/api/ops/v1/links/serial-ports",
            Some(&cookie),
            "",
        );
        assert_eq!(ports.status, 200, "{}", ports.body);
        assert!(json(&ports).is_array());
    }
    let server = start(root.path());
    let cookie = login(&server);
    let rates = call(
        &server,
        "GET",
        "/api/ops/v1/stream-rates",
        Some(&cookie),
        "",
    );
    assert_eq!(json(&rates), json!({ "radio_hz": 2, "ip_hz": 8 }));
    drop(server);

    let db = simi_store::rusqlite::Connection::open(root.path().join("var/gcs.db")).unwrap();
    let rows: Vec<(String, String)> = db
        .prepare(
            "SELECT result, params_json FROM audit_events
             WHERE kind = 'ops.link.stream_rates' ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 1, "only the change that committed: {rows:?}");
    assert_eq!(rows[0].0, "accepted");
    let set: Value = serde_json::from_str(&rows[0].1).unwrap();
    assert_eq!(
        set,
        json!({ "radio_hz": 2, "ip_hz": 8 }),
        "the row names the rates"
    );
}

#[test]
fn removing_a_link_follows_the_real_armed_state_and_a_quiet_vehicle_needs_confirmation() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());
    let add = |vehicle: &FakeVehicle| {
        let added = call(
            &server,
            "POST",
            "/api/ops/v1/links",
            Some(&cookie),
            &tcp_link(vehicle.port),
        );
        assert_eq!(added.status, 201, "{}", added.body);
        json(&added)["id"].as_u64().unwrap()
    };

    let disarmed = FakeVehicle::start(21, false);
    let link = add(&disarmed);
    eventually(
        "a disarmed vehicle's sole route goes without confirmation",
        || {
            let reply = call(
                &server,
                "DELETE",
                &format!("/api/ops/v1/links/{link}"),
                Some(&cookie),
                "",
            );
            assert!(matches!(reply.status, 204 | 409), "{}", reply.body);
            reply.status == 204
        },
    );

    let quiet = FakeVehicle::start(22, false);
    let link = add(&quiet);
    eventually("22 is heard", || {
        links(&server, &cookie)["links"][0]["vehicles"] == json!([22])
    });
    quiet.go_quiet();
    eventually("22 is lost and its link hears nobody", || {
        let view = links(&server, &cookie);
        view["links"][0]["vehicles"] == json!([])
            && view["vehicles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|vehicle| vehicle["sysid"] == 22 && vehicle["route"]["state"] == "lost")
    });
    let path = format!("/api/ops/v1/links/{link}");
    let asked = call(&server, "DELETE", &path, Some(&cookie), "");
    assert_eq!(asked.status, 409, "{}", asked.body);
    assert_eq!(json(&asked)["code"], "confirm_required");
    assert_eq!(json(&asked)["params"]["vehicle_name"], "22");
    let removed = call(
        &server,
        "DELETE",
        &format!("{path}?confirm=22"),
        Some(&cookie),
        "",
    );
    assert_eq!(removed.status, 204, "{}", removed.body);
}

#[test]
fn admin_link_decisions_are_audited_and_refuse_what_they_do_not_know() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());
    let retire = call(
        &server,
        "POST",
        "/api/ops/v1/links/signing/11/retire/1",
        Some(&cookie),
        "",
    );
    assert_eq!(retire.status, 204, "nothing to retire is not an error");
    let no_vehicle = call(
        &server,
        "POST",
        "/api/ops/v1/links/signing/0/retire/1",
        Some(&cookie),
        "",
    );
    assert_eq!(json(&no_vehicle)["code"], "invalid_sysid");
    let trust = call(
        &server,
        "POST",
        "/api/ops/v1/vehicles/11/identity/trust/uid:00000000000000ab",
        Some(&cookie),
        "",
    );
    assert_eq!(trust.status, 409);
    assert_eq!(json(&trust)["code"], "unknown_board");
    let bad = call(
        &server,
        "POST",
        "/api/ops/v1/vehicles/11/identity/trust/serial:1",
        Some(&cookie),
        "",
    );
    assert_eq!(json(&bad)["code"], "invalid_board");
    let sysid = call(
        &server,
        "POST",
        "/api/ops/v1/vehicles/0/identity/trust/uid:00000000000000ab",
        Some(&cookie),
        "",
    );
    assert_eq!(json(&sysid)["code"], "invalid_sysid");
    drop(server);

    let db = simi_store::rusqlite::Connection::open(root.path().join("var/gcs.db")).unwrap();
    let rows: Vec<(String, String)> = db
        .prepare(
            "SELECT kind, params_json FROM audit_events
             WHERE kind IN ('ops.link.retire_signing_key', 'ops.identity.trust_board') ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert_eq!(rows[0].0, "ops.link.retire_signing_key");
    let retired: Value = serde_json::from_str(&rows[0].1).unwrap();
    assert_eq!(
        (&retired["sysid"], &retired["version"]),
        (&json!("11"), &json!("1")),
        "the audit row names the vehicle, so its history shows it"
    );
    let trusted: Value = serde_json::from_str(&rows[2].1).unwrap();
    assert_eq!(
        trusted["board"], "uid:00000000000000ab",
        "the audit row names the board"
    );
}
