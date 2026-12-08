//! RTK profiles and the caster test on the real binary, against a fake caster on 127.0.0.1.

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

use common::{call, first_admin, json, start};

const PASSWORD: &str = "Caster-Pa55-e2e-41c7";

/// A widely quoted RTCM 3 message 1005 example frame, with a valid CRC-24Q.
const RTCM_1005: [u8; 25] = [
    0xD3, 0x00, 0x13, 0x3E, 0xD7, 0xD3, 0x02, 0x02, 0x98, 0x0E, 0xDE, 0xEF, 0x34, 0xB4, 0xBD, 0x62,
    0xAC, 0x09, 0x41, 0x98, 0x6F, 0x33, 0x36, 0x0B, 0x98,
];

/// Answers one NTRIP request with a 200 head, a few junk bytes, and `RTCM_1005`, and sends
/// back the request head it read.
fn fake_caster() -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (heads, received) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if socket.read(&mut byte).unwrap() == 0 {
                return;
            }
            head.push(byte[0]);
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: gnss/data\r\n\r\n\x00\x01")
            .unwrap();
        socket.write_all(&RTCM_1005).unwrap();
        heads.send(String::from_utf8(head).unwrap()).unwrap();
    });
    (port, received)
}

fn contains(bytes: &[u8], needle: &str) -> bool {
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[test]
fn ntrip_test_reports_first_rtcm() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());
    let (port, heads) = fake_caster();

    let body = serde_json::json!({
        "name": "Base A",
        "caster": "127.0.0.1",
        "port": port,
        "mountpoint": "RTCM32",
        "username": "surveyor",
        "password": { "action": "set", "value": PASSWORD },
    });
    let reply = call(
        &server,
        "POST",
        "/api/fleet/v1/rtk-profiles",
        Some(&cookie),
        &body.to_string(),
    );
    assert_eq!(reply.status, 201, "{}", reply.body);
    assert!(!reply.body.contains(PASSWORD));
    let id = json(&reply)["id"].as_str().unwrap().to_owned();

    let reply = call(
        &server,
        "POST",
        &format!("/api/fleet/v1/rtk-profiles/{id}/test"),
        Some(&cookie),
        "",
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let result = json(&reply);
    assert_eq!(result["tested_from"], "gcs");
    assert_eq!(result["outcome"]["kind"], "first_rtcm");
    assert_eq!(result["outcome"]["message_type"], 1005);
    assert!(!reply.body.contains(PASSWORD));
    let head = heads.recv().unwrap();
    assert!(head.starts_with("GET /RTCM32 HTTP/1.1\r\n"), "{head}");
    assert!(head.contains("Authorization: Basic "), "{head}");

    drop(server);
    let secrets = std::fs::read_to_string(root.path().join("var/gcs-secrets.json")).unwrap();
    assert!(secrets.contains(PASSWORD));
    for dir in ["var", "logs"] {
        for entry in std::fs::read_dir(root.path().join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if path.ends_with("gcs-secrets.json") || !path.is_file() {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !contains(&bytes, PASSWORD),
                "the password is in {}",
                path.display()
            );
        }
    }
}
