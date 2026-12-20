//! G8-03 frozen acceptance tests on the real binary: design rows R14 and R18. A restore moves a
//! whole GCS to a second instance, and the account CLI keeps off a restore that is pending.
//! Nothing here waits against a deadline: a wait ends when the server answers, exits or
//! listens.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::{Server, call, first_admin, json, login};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use simi_identity::GcsIdentity;
use simi_store::rusqlite;

const BACKUP_PASSWORD: &str = "a backup password that is long enough";
const DEVICE: &str = "dx-0123456789ABCDEF";
const SORTIE: &str = "0b6c1d2e-3f40-4a5b-8c6d-7e8f90a1b2c3";
const FLIGHT: &[u8] = b"the flight log the vehicle gave back";
const BOUNDARY: &str = "simi-restore-roundtrip";

/// `common::start` without its deadline: the binary on `root`, waited for until it listens.
fn start(root: &Path) -> Server {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let web = root.join("web");
    std::fs::create_dir_all(web.join("assets")).unwrap();
    std::fs::write(web.join("index.html"), "<div id=\"root\"></div>").unwrap();
    std::fs::create_dir_all(root.join("var")).unwrap();
    std::fs::write(
        root.join("var/gcs-config.json"),
        format!(
            r#"{{"http_port": {port}, "studio_link_listen": "127.0.0.1", "studio_link_port": 0, "transfer_port": 0, "web_dir": "web", "hostnames": ["gcs-pc"]}}"#
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_simi-gcs"))
        .args(["serve", "--root"])
        .arg(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut server = Server { child, port };
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            server.child.try_wait().unwrap().is_none(),
            "simi-gcs exited before it listened"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    server
}

/// One HTTP/1.1 exchange with a binary body. Returns the status, the lowercased head and the
/// body, de-chunked.
fn exchange(server: &Server, head: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    stream
        .write_all(format!("{head}Connection: close\r\n\r\n").as_bytes())
        .unwrap();
    stream.write_all(body).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let mut body = raw[split + 4..].to_vec();
    if head.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    (head[9..12].parse().unwrap(), head, body)
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line = raw
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("a chunk size line");
        let size_text = String::from_utf8_lossy(&raw[..line]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap().trim(), 16).unwrap();
        raw = &raw[line + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

fn get_json(server: &Server, path: &str, cookie: &str) -> Value {
    let reply = call(server, "GET", path, Some(cookie), "");
    assert_eq!(reply.status, 200, "{path}: {}", reply.body);
    json(&reply)
}

/// A vehicle, a held sortie with its archive file, written while the server is stopped.
fn hold_records(root: &Path) {
    let conn = rusqlite::Connection::open(root.join("var/gcs.db")).unwrap();
    conn.execute_batch(
        "INSERT INTO registry_vehicles (sysid, name, color, visible, notes, registered_at,
             updated_at)
         VALUES (7, 'alpha', 'blue', 1, '', 0, 0);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sorties (device_id, sortie_id, generation, origin, sysid, armed_at_ms,
             disarmed_at_ms, end_reason, holding, archive_state, indexed_at_ms)
         VALUES (?1, ?2, 1, 'real', 7, NULL, NULL, 'disarm', 'all', 'ok', 0)",
        rusqlite::params![DEVICE, SORTIE],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sortie_files (device_id, sortie_id, path, role, sha256, bytes)
         VALUES (?1, ?2, 'flight.bin', 'log', ?3, ?4)",
        rusqlite::params![
            DEVICE,
            SORTIE,
            hex::encode(Sha256::digest(FLIGHT)),
            FLIGHT.len() as i64
        ],
    )
    .unwrap();
    drop(conn);
    let file = root.join(format!("var/sorties/{DEVICE}/{SORTIE}/g1/flight.bin"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, FLIGHT).unwrap();
}

fn gcs_id(root: &Path) -> String {
    let (identity, _) = GcsIdentity::load_or_create(&root.join("var/gcs-identity.key")).unwrap();
    identity.gcs_id().to_owned()
}

/// What another instance must see the same after the restore.
fn records(server: &Server, cookie: &str) -> Value {
    json!({
        "vehicles": get_json(server, "/api/fleet/v1/vehicles", cookie),
        "missions": get_json(server, "/api/ops/v1/missions", cookie),
        "sorties": get_json(server, "/api/ops/v1/sorties", cookie),
        "sortie": get_json(server, &format!("/api/ops/v1/sorties/{DEVICE}/{SORTIE}"), cookie),
    })
}

fn restore_form(sealed: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    write!(
        body,
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\n{BACKUP_PASSWORD}\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.dxsbak\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n"
    )
    .unwrap();
    body.extend_from_slice(sealed);
    write!(body, "\r\n--{BOUNDARY}--\r\n").unwrap();
    body
}

/// R14. A's admin, vehicles, missions, sorties and identity come back on a second instance from
/// a sealed export, uploaded with the install token before B has an admin.
#[test]
fn restore_roundtrip() {
    let a_root = tempfile::tempdir().unwrap();
    let a = start(a_root.path());
    let admin = first_admin(&a, a_root.path());
    let plan = json!({
        "version": 1, "name": "patrol", "fences": [], "safety": {}, "lanes": [],
        "head": [
            { "id": "t", "item": { "kind": "takeoff", "alt": { "m": 20.0, "frame": "relative" } } },
            { "id": "w", "item": { "kind": "waypoint", "at": { "lat_deg": 36.351, "lon_deg": 127.381 },
                                   "alt": { "m": 30.0, "frame": "relative" }, "hold_s": 0.0, "accept_radius_m": 0.0 } },
        ],
        "tail": [{ "id": "end", "item": { "kind": "rtl" } }],
    });
    let mission = call(
        &a,
        "POST",
        "/api/ops/v1/missions",
        Some(&admin),
        &json!({ "folder": null, "plan": plan }).to_string(),
    );
    assert_eq!(mission.status, 200, "{}", mission.body);
    drop(a);
    hold_records(a_root.path());

    let a = start(a_root.path());
    let admin = login(&a);
    let started = call(
        &a,
        "POST",
        "/api/platform/v1/backups",
        Some(&admin),
        &json!({ "include_sortie_archives": true }).to_string(),
    );
    assert_eq!(started.status, 202, "{}", started.body);
    let id = json(&started)["id"].as_i64().unwrap();
    let run = loop {
        let listed = get_json(&a, "/api/platform/v1/backups", &admin);
        let run = listed["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| run["id"] == id)
            .cloned()
            .unwrap();
        if run["outcome"] != "running" {
            break run;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(run["outcome"], "done", "{run}");
    let export = json!({ "password": BACKUP_PASSWORD, "destination": "download" }).to_string();
    let (status, _, sealed) = exchange(
        &a,
        &format!(
            "POST /api/platform/v1/backups/{id}/export HTTP/1.1\r\nHost: localhost:{}\r\n\
             Cookie: {admin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            a.port,
            export.len()
        ),
        export.as_bytes(),
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&sealed));
    assert!(sealed.starts_with(b"DXSKYBK1"), "a sealed backup");
    let seen_on_a = records(&a, &admin);
    let a_gcs_id = gcs_id(a_root.path());
    drop(a);

    let b_root = tempfile::tempdir().unwrap();
    let mut b = start(b_root.path());
    let token = std::fs::read_to_string(b_root.path().join("var/install-token")).unwrap();
    let form = restore_form(&sealed);
    let accepted = loop {
        let (status, _, body) = exchange(
            &b,
            &format!(
                "POST /api/platform/v1/restore HTTP/1.1\r\nHost: localhost:{}\r\n\
                 X-Setup-Token: {}\r\nContent-Type: multipart/form-data; boundary={BOUNDARY}\r\n\
                 Content-Length: {}\r\n",
                b.port,
                token.trim(),
                form.len()
            ),
            &form,
        );
        let answer: Value = serde_json::from_slice(&body)
            .unwrap_or_else(|_| panic!("{status}: {}", String::from_utf8_lossy(&body)));
        if status == 409 && answer["code"] == "links_settling" {
            let wait = answer["params"]["retry_after_s"].as_u64().unwrap_or(1);
            std::thread::sleep(Duration::from_secs(wait.max(1)));
            continue;
        }
        assert_eq!(status, 202, "{answer}");
        break answer;
    };
    assert_eq!(accepted["source"], "upload", "{accepted}");
    assert_eq!(accepted["gcs_id"], a_gcs_id.as_str(), "{accepted}");
    let exited = b.child.wait().unwrap();
    assert_eq!(exited.code(), Some(75), "B stops to restart: {exited:?}");

    let b = start(b_root.path());
    let needed = call(&b, "GET", "/api/auth/v1/first-admin", None, "");
    assert_eq!(needed.status, 200, "{}", needed.body);
    assert_eq!(json(&needed)["needed"], false, "A's admin exists on B");
    let cookie = login(&b);
    assert_eq!(records(&b, &cookie), seen_on_a, "B holds A's records");
    assert_eq!(
        std::fs::read(
            b_root
                .path()
                .join(format!("var/sorties/{DEVICE}/{SORTIE}/g1/flight.bin"))
        )
        .unwrap(),
        FLIGHT,
        "the sortie's archive file came with it"
    );
    drop(b);
    assert_eq!(gcs_id(b_root.path()), a_gcs_id, "B is A's GCS identity");
}

/// R18. The account CLI writes the live DB; while a restore is pending it would write the set
/// the next start replaces, so it refuses and names the restore.
#[test]
fn reset_password_refuses_while_a_restore_is_pending() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    first_admin(&server, root.path());
    drop(server);
    let var = root.path().join("var");
    std::fs::create_dir_all(var.join("restore")).unwrap();
    std::fs::write(
        var.join("restore/pending.json"),
        json!({
            "restore_id": "r-pending-1",
            "phase": "swapping",
            "actor": "user:admin",
            "source": "upload",
            "run_id": 1,
            "gcs_id": "gcs-0000000000000000",
            "snapshot_at_ms": 0,
            "members": [],
            "added": [],
            "marker_added": false,
        })
        .to_string(),
    )
    .unwrap();
    let db_set = || -> Vec<(String, Option<Vec<u8>>)> {
        ["gcs.db", "gcs.db-wal", "gcs.db-shm"]
            .iter()
            .map(|name| ((*name).to_owned(), std::fs::read(var.join(name)).ok()))
            .collect()
    };
    let before = db_set();

    let output = Command::new(env!("CARGO_BIN_EXE_simi-gcs"))
        .args(["reset-password", "admin", "--root"])
        .arg(root.path())
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "refused: {said}");
    assert!(said.contains("r-pending-1"), "names the restore: {said}");
    assert!(
        !said.contains("temporary password for"),
        "no password is given: {said}"
    );
    assert!(db_set() == before, "the live DB is unchanged");
}
