//! RTK caster passwords and the VWorld key share `var/gcs-secrets.json` on the real binary.
//! Whichever is written last, both survive a restart, and neither shows up in any other file.

mod common;

use std::path::{Path, PathBuf};

use common::{Server, call, first_admin, json, login, start};
use serde_json::{Value, json};

const PASSWORD: &str = "Caster-Pa55-shared-9d2e";
const KEY: &str = "VWORLDKEY-SHARED-0123-4567";

#[derive(Clone, Copy, Debug)]
enum Write {
    RtkPassword,
    VworldKey,
}

fn write(server: &Server, admin: &str, what: Write) {
    let reply = match what {
        Write::RtkPassword => call(
            server,
            "POST",
            "/api/fleet/v1/rtk-profiles",
            Some(admin),
            &json!({
                "name": "Base A",
                "caster": "127.0.0.1",
                "mountpoint": "RTCM32",
                "username": "surveyor",
                "password": { "action": "set", "value": PASSWORD },
            })
            .to_string(),
        ),
        Write::VworldKey => call(
            server,
            "PUT",
            "/api/platform/v1/vworld-key",
            Some(admin),
            &json!({ "key": KEY }).to_string(),
        ),
    };
    assert!(
        reply.status == 200 || reply.status == 201,
        "{what:?}: {}",
        reply.body
    );
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_under(&path));
        } else {
            files.push(path);
        }
    }
    files
}

fn both_survive_a_restart(order: [Write; 2]) {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());
    for what in order {
        write(&server, &admin, what);
    }
    drop(server);

    let server = start(root.path());
    let admin = login(&server);
    let rtks = json(&call(
        &server,
        "GET",
        "/api/fleet/v1/rtk-profiles",
        Some(&admin),
        "",
    ));
    assert_eq!(rtks["profiles"][0]["password"]["version"], 1, "{rtks}");
    let vworld = json(&call(
        &server,
        "GET",
        "/api/platform/v1/vworld-key",
        Some(&admin),
        "",
    ));
    assert_eq!(vworld["stored"]["version"], 1, "{vworld}");
    drop(server);

    let secrets_file = root.path().join("var/gcs-secrets.json");
    let secrets: Value =
        serde_json::from_str(&std::fs::read_to_string(&secrets_file).unwrap()).unwrap();
    let rtk_key = format!(
        "secret://rtk/{}",
        rtks["profiles"][0]["id"].as_str().unwrap()
    );
    assert_eq!(secrets[&rtk_key]["value"], PASSWORD, "{order:?}");
    assert_eq!(secrets["secret://vworld/key"]["value"], KEY, "{order:?}");

    let mut leaked = Vec::new();
    for dir in ["var", "logs"] {
        for file in files_under(&root.path().join(dir)) {
            if file == secrets_file {
                continue;
            }
            let bytes = std::fs::read(&file).unwrap();
            for secret in [PASSWORD, KEY] {
                if bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes())
                {
                    leaked.push((secret, file.clone()));
                }
            }
        }
    }
    assert!(leaked.is_empty(), "{order:?}: {leaked:?}");
}

#[test]
fn rtk_password_then_vworld_key_both_survive_a_restart() {
    both_survive_a_restart([Write::RtkPassword, Write::VworldKey]);
}

#[test]
fn vworld_key_then_rtk_password_both_survive_a_restart() {
    both_survive_a_restart([Write::VworldKey, Write::RtkPassword]);
}
