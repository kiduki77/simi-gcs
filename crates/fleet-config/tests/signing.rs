//! MAVLink signing per vehicle over HTTP: staging, enforcing, relaxing and rotating as runs, each
//! behind its appendix B site (spec FLT-23, FLT-24). A vehicle whose armed state is unknown is
//! refused like an armed one; the old GCS let a vehicle with no status through.

mod support;

use support::*;

impl Gcs {
    async fn signing_preview(&self, action: &str, site: &Value) -> Value {
        let (status, preview) = self
            .call(
                OPERATOR,
                "POST",
                "/runs/preview",
                Some(json!({ "kind": "site_signing", "action": action, "site_profile": site })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        preview
    }

    /// Previews and runs `action` at the site, and returns the preview and the ended run.
    async fn sign(&self, action: &str, site: &Value) -> (Value, Value) {
        let preview = self.signing_preview(action, site).await;
        let (status, run) = self.start(&preview).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        (preview, self.ended(&run).await)
    }

    async fn view(&self, sysid: u8) -> Value {
        let (status, view) = self
            .call(
                OPERATOR,
                "GET",
                &format!("/vehicles/{sysid}/link-signing"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        view
    }

    /// Every stored MAVLink key, hex, as the secrets file holds it.
    fn keys(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.dir.path().join("gcs-secrets.json")).unwrap();
        let file: Value = serde_json::from_str(&text).unwrap();
        file.as_object()
            .unwrap()
            .iter()
            .filter(|(reference, _)| reference.starts_with("secret://mavlink/"))
            .map(|(_, entry)| entry["value"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn audit_text(&self) -> String {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare("SELECT params_json FROM audit_events")?;
                let rows: Vec<String> = statement
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok::<_, simi_store::StoreError>(rows.join("\n"))
            })
            .await
            .unwrap()
    }

    /// No key in any response given, the audit trail or `gcs.db`.
    async fn assert_no_key_leaks(&self, shown: &[&Value]) {
        let audit = self.audit_text().await;
        let db = std::fs::read(self.dir.path().join("gcs.db")).unwrap();
        let db = String::from_utf8_lossy(&db);
        for key in self.keys() {
            assert_eq!(key.len(), 64);
            for value in shown {
                assert!(!value.to_string().contains(&key), "a key in a response");
            }
            assert!(!audit.contains(&key), "a key in the audit trail");
            assert!(!db.contains(&key), "a key in gcs.db");
        }
    }
}

fn entry_versions(links: &Links, sysid: u8) -> Option<(u32, Option<u32>, bool)> {
    links.entry(sysid).map(|entry| {
        (
            entry.current.version,
            entry.pending.map(|pending| pending.version),
            entry.enforce_inbound,
        )
    })
}

/// The signing view and the config status answer only for a vehicle the GCS has, so neither
/// makes up a vehicle for a sysid it was asked about. Vehicle 3 stays registered unpaired. Signing
/// also knows an unregistered vehicle a site names (9) or a link heard (8), since a vehicle
/// without a companion is signed over its link; its config status stays refused.
#[tokio::test]
async fn only_a_vehicle_the_gcs_has_has_a_signing_view_or_config_status() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.agents.unpair(3);
    let (status, body) = gcs
        .call(
            ADMIN,
            "PUT",
            "/vehicles/9/site-profile",
            Some(json!({ "site_profile": site })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    gcs.agents.1.fc_signs(8, 1);
    for sysid in [8, 9] {
        assert_eq!(gcs.view(sysid).await["sysid"], sysid);
        let (status, body) = gcs
            .call(OPERATOR, "GET", &format!("/vehicles/{sysid}/config"), None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], "unknown_vehicle");
    }
    for path in ["/vehicles/77/link-signing", "/vehicles/77/config"] {
        let (status, body) = gcs.call(OPERATOR, "GET", path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(body["code"], "unknown_vehicle", "{path}");
    }
    for path in ["/vehicles/3/link-signing", "/vehicles/3/config"] {
        let (status, body) = gcs.call(OPERATOR, "GET", path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["sysid"], 3, "{path}");
    }
}

#[tokio::test]
async fn b_site_signing_stage() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.agents.unpair(3);
    gcs.vehicles.forget(2);

    let preview = gcs.signing_preview("stage", &site).await;
    assert_eq!(
        verdicts(&preview),
        [
            (1, "included".to_owned()),
            (2, "armed_unknown".to_owned()),
            (3, "included".to_owned()),
        ],
        "a vehicle with no status is refused, not passed: {preview}"
    );
    assert_eq!(preview["targets"][0]["delivery"], "companion");
    assert_eq!(preview["targets"][2]["delivery"], "link");

    let (status, run) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let run = gcs.ended(&run).await;
    assert_eq!(
        outcomes(&run),
        [(1, "succeeded".to_owned()), (3, "succeeded".to_owned())],
        "{run}"
    );

    assert_eq!(
        gcs.agents.sent_secrets(1),
        ["secret://mavlink/vehicle-1"],
        "the push carries this vehicle's key and no other"
    );
    let signing = &gcs.agents.document_of(1)["mavlink"]["signing"];
    assert_eq!(signing["enabled"], true);
    assert_eq!(signing["credential_ref"], "secret://mavlink/vehicle-1");
    assert_eq!(*gcs.links.setups.lock().unwrap(), [(3, 1)]);
    assert!(gcs.links.entry(2).is_none());
    for sysid in [1, 3] {
        let entry = gcs.links.entry(sysid).unwrap();
        assert!(
            entry.require_signed_beacon,
            "a signing vehicle's beacons must be signed"
        );
        assert!(!entry.enforce_inbound);
        let view = gcs.view(sysid).await;
        assert_eq!(view["stage"], "fc_signing", "{view}");
        assert_eq!(view["can_edit"], false);
    }
    assert_ne!(
        gcs.links.entry(1).unwrap().current.key,
        gcs.links.entry(3).unwrap().current.key,
        "each vehicle has its own key"
    );

    let stages = gcs.audit_params("fleet.signing.stage").await;
    let sysids: Vec<_> = stages.iter().map(|row| row["sysid"].clone()).collect();
    assert_eq!(sysids, [json!(1), json!(3)]);
    let view = gcs.view(1).await;
    gcs.assert_no_key_leaks(&[&preview, &run, &view]).await;

    let preview = gcs.signing_preview("stage", &site).await;
    assert_eq!(preview["targets"][0]["reason"], "already_signing");
}

#[tokio::test]
async fn b_site_signing_enforce() {
    let (gcs, site) = Gcs::with_site().await;
    let preview = gcs.signing_preview("enforce", &site).await;
    assert!(
        verdicts(&preview)
            .iter()
            .all(|(_, verdict)| verdict == "stage_not_ready"),
        "{preview}"
    );

    gcs.links.deaf.lock().unwrap().insert(2);
    let (_, run) = gcs.sign("stage", &site).await;
    assert_eq!(
        outcomes(&run),
        [
            (1, "succeeded".to_owned()),
            (2, "failed:fc_not_signing".to_owned()),
            (3, "not_started".to_owned()),
        ],
        "{run}"
    );
    gcs.links.deaf.lock().unwrap().clear();
    gcs.links.fc_signs(2, 1);
    let (preview, _) = gcs.sign("stage", &site).await;
    assert_eq!(preview["targets"][1]["reason"], "already_signing");

    gcs.vehicles.set(2, Armed::Armed);
    gcs.vehicles.forget(3);
    let (preview, run) = gcs.sign("enforce", &site).await;
    assert_eq!(
        verdicts(&preview),
        [
            (1, "included".to_owned()),
            (2, "armed".to_owned()),
            (3, "armed_unknown".to_owned()),
        ]
    );
    assert_eq!(outcomes(&run), [(1, "succeeded".to_owned())]);
    assert_eq!(entry_versions(&gcs.links, 1), Some((1, None, true)));
    assert_eq!(entry_versions(&gcs.links, 2).map(|e| e.2), Some(false));
    assert_eq!(gcs.view(1).await["stage"], "enforced");
    let rows = gcs.audit_params("fleet.signing.enforce").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sysid"], 1);
    assert_eq!(rows[0]["enforce"], true);

    let preview = gcs.signing_preview("enforce", &site).await;
    assert_eq!(preview["targets"][0]["reason"], "already_enforced");

    let gcs = gcs.restart().await;
    assert_eq!(
        entry_versions(&gcs.links, 1),
        Some((1, None, true)),
        "enforcement survives a restart"
    );
}

#[tokio::test]
async fn b_site_signing_relax() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.sign("stage", &site).await;
    gcs.sign("enforce", &site).await;
    for sysid in [1, 2, 3] {
        assert_eq!(entry_versions(&gcs.links, sysid).map(|e| e.2), Some(true));
    }

    gcs.vehicles.set(2, Armed::Armed);
    gcs.vehicles.forget(3);
    let (preview, run) = gcs.sign("relax", &site).await;
    assert_eq!(
        verdicts(&preview),
        [
            (1, "included".to_owned()),
            (2, "armed".to_owned()),
            (3, "armed_unknown".to_owned()),
        ]
    );
    assert_eq!(outcomes(&run), [(1, "succeeded".to_owned())]);
    assert_eq!(entry_versions(&gcs.links, 1), Some((1, None, false)));
    assert_eq!(entry_versions(&gcs.links, 2).map(|e| e.2), Some(true));
    assert_eq!(gcs.view(1).await["stage"], "fc_signing");
    assert!(
        gcs.links.entry(1).unwrap().require_signed_beacon,
        "relaxing keeps beacons signed"
    );
    let rows = gcs.audit_params("fleet.signing.relax").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sysid"], 1);

    let preview = gcs.signing_preview("relax", &site).await;
    assert_eq!(preview["targets"][0]["reason"], "not_enforced");
}

#[tokio::test]
async fn b_site_signing_rotate() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.sign("stage", &site).await;
    gcs.sign("enforce", &site).await;
    let before = gcs.links.entry(1).unwrap().current.key;

    gcs.links.deaf.lock().unwrap().insert(2);
    gcs.vehicles.set(3, Armed::Armed);
    let (preview, run) = gcs.sign("rotate", &site).await;
    assert_eq!(
        verdicts(&preview),
        [
            (1, "included".to_owned()),
            (2, "included".to_owned()),
            (3, "armed".to_owned()),
        ]
    );
    assert_eq!(
        outcomes(&run),
        [
            (1, "succeeded".to_owned()),
            (2, "failed:fc_not_signing".to_owned())
        ],
        "{run}"
    );
    assert_eq!(
        entry_versions(&gcs.links, 1),
        Some((2, None, true)),
        "the new key is current once the vehicle signs with it"
    );
    assert_ne!(gcs.links.entry(1).unwrap().current.key, before);
    assert_eq!(
        entry_versions(&gcs.links, 2),
        Some((1, Some(2), true)),
        "the old key stays current while the vehicle has not moved over"
    );
    assert_eq!(entry_versions(&gcs.links, 3), Some((1, None, true)));
    assert_eq!(gcs.view(2).await["rotating"], true);
    assert_eq!(
        gcs.agents.sent_secrets(2),
        ["secret://mavlink/vehicle-2", "secret://mavlink/vehicle-2"]
    );

    let preview = gcs.signing_preview("rotate", &site).await;
    assert_eq!(preview["targets"][1]["reason"], "rotation_in_progress");
    let rows = gcs.audit_params("fleet.signing.rotate").await;
    let sysids: Vec<_> = rows.iter().map(|row| row["sysid"].clone()).collect();
    assert_eq!(sysids, [json!(1), json!(2)]);
    gcs.assert_no_key_leaks(&[&preview, &run]).await;

    gcs.links.deaf.lock().unwrap().clear();
    gcs.links.fc_signs(2, 2);
    tokio::time::timeout(Duration::from_secs(5), async {
        while entry_versions(&gcs.links, 2) != Some((2, None, true)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the rotation ends once the vehicle signs with the new key");
    assert_eq!(gcs.keys().len(), 3, "replaced keys leave the secrets file");
}

#[tokio::test]
async fn b_site_signing_rotate_resume() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.agents.unpair(1);
    gcs.sign("stage", &site).await;
    assert_eq!(*gcs.links.setups.lock().unwrap(), [(1, 1)]);

    *gcs.links.refuse.lock().unwrap() = true;
    let preview = gcs.signing_preview("rotate", &site).await;
    let (status, run) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let run = gcs.ended(&run).await;
    assert_eq!(outcomes(&run)[0], (1, "failed:link_refused".to_owned()));
    assert_eq!(entry_versions(&gcs.links, 1), Some((1, Some(2), false)));

    gcs.vehicles.set(1, Armed::Armed);
    *gcs.links.refuse.lock().unwrap() = false;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        *gcs.links.setups.lock().unwrap(),
        [(1, 1)],
        "an armed vehicle's rotation waits"
    );
    gcs.vehicles.forget(1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        *gcs.links.setups.lock().unwrap(),
        [(1, 1)],
        "so does one whose armed state is unknown"
    );

    gcs.vehicles.set(1, Armed::Disarmed);
    tokio::time::timeout(Duration::from_secs(5), async {
        while entry_versions(&gcs.links, 1) != Some((2, None, false)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the rotation resumes once the vehicle is disarmed");
    assert_eq!(*gcs.links.setups.lock().unwrap(), [(1, 1), (1, 2)]);
    let rows = gcs.audit_params("fleet.signing.rotate_resume").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sysid"], 1);
}

/// Spec A-16: SETUP_SIGNING carries the key in the clear, so over a network link it goes only
/// when the admin starting the run names the vehicle, and that is audited with the link.
#[tokio::test]
async fn a16_plaintext_key_over_a_network_link_needs_an_acknowledgement() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.agents.unpair(3);
    *gcs.links.network.lock().unwrap() = true;

    let preview = gcs.signing_preview("stage", &site).await;
    assert_eq!(
        preview["targets"][2]["needs_plaintext_ack"], true,
        "{preview}"
    );
    assert!(
        preview["targets"][0].get("needs_plaintext_ack").is_none(),
        "a companion's key goes sealed: {preview}"
    );
    let (status, refused) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "plaintext_key_not_acknowledged");
    assert_eq!(refused["params"]["sysids"], json!([3]));
    assert!(gcs.links.setups.lock().unwrap().is_empty(), "nothing sent");

    let (status, run) = gcs.start_acknowledging(&preview, &[3]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let run = gcs.ended(&run).await;
    assert_eq!(outcomes(&run)[2], (3, "succeeded".to_owned()), "{run}");
    assert_eq!(*gcs.links.setups.lock().unwrap(), [(3, 1)]);

    let sent = gcs.audit_params("fleet.signing.key_over_link").await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["sysid"], 3);
    assert_eq!(sent[0]["acknowledged"], true);
    assert_eq!(sent[0]["direct"], false);
    assert_eq!(sent[0]["link"]["link_id"], 1);
    assert_eq!(sent[0]["link"]["endpoint"]["host"], "10.0.0.5");
    let started = gcs.audit_params("fleet.run.start").await;
    assert_eq!(started[0]["acknowledge_plaintext_key"], json!([3]));
    let staged = gcs.audit_params("fleet.signing.stage").await;
    assert_eq!(staged[0]["link"]["endpoint"]["transport"], "udp_client");
    gcs.assert_no_key_leaks(&[&preview, &run]).await;
}

#[tokio::test]
async fn a16_a_cable_needs_no_acknowledgement() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.agents.unpair(3);
    let (preview, run) = gcs.sign("stage", &site).await;
    assert!(preview["targets"][2].get("needs_plaintext_ack").is_none());
    assert_eq!(outcomes(&run)[2], (3, "succeeded".to_owned()));
    let sent = gcs.audit_params("fleet.signing.key_over_link").await;
    assert_eq!(
        (sent[0]["direct"].clone(), sent[0]["acknowledged"].clone()),
        (json!(true), json!(false))
    );
}

#[tokio::test]
async fn a_key_delivery_that_changed_since_the_preview_is_a_stale_plan() {
    let (gcs, site) = Gcs::with_site().await;
    let preview = gcs.signing_preview("stage", &site).await;
    assert_eq!(preview["targets"][2]["delivery"], "companion");
    gcs.agents.unpair(3);
    let (status, stale) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["code"], "plan_stale");
    assert_eq!(stale["params"]["changed"], json!([3]), "{stale}");
    assert!(gcs.links.setups.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_deferred_rotation_never_sends_a_key_in_the_clear_without_the_runs_acknowledgement() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.agents.unpair(1);
    gcs.sign("stage", &site).await;
    *gcs.links.refuse.lock().unwrap() = true;
    gcs.sign("rotate", &site).await;
    assert_eq!(entry_versions(&gcs.links, 1), Some((1, Some(2), false)));

    *gcs.links.network.lock().unwrap() = true;
    *gcs.links.refuse.lock().unwrap() = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !gcs.signings.standing_alerts().contains(&(
            Sysid::new(1).unwrap(),
            fleet_config::ALERT_ROTATION_NEEDS_ACK,
        )) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("an alert stands while the rotation waits");
    assert_eq!(
        *gcs.links.setups.lock().unwrap(),
        [(1, 1)],
        "the run cabled the key and acknowledged nothing, so a network link gets nothing"
    );

    *gcs.links.network.lock().unwrap() = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while entry_versions(&gcs.links, 1) != Some((2, None, false)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("back on a cable, the rotation resumes");
    assert!(gcs.signings.standing_alerts().is_empty());
}

#[tokio::test]
async fn a_compromised_rotation_drops_the_old_key_once_the_vehicle_moves() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.sign("stage", &site).await;
    let (_, run) = gcs.sign("rotate", &site).await;
    assert_eq!(outcomes(&run)[0], (1, "succeeded".to_owned()));
    assert!(
        gcs.links.retired.lock().unwrap().is_empty(),
        "an ordinary rotation keeps it a day"
    );

    let (_, run) = gcs.sign("rotate_compromised", &site).await;
    assert_eq!(outcomes(&run)[0], (1, "succeeded".to_owned()), "{run}");
    assert_eq!(
        *gcs.links.retired.lock().unwrap(),
        [(1, 2), (2, 2), (3, 2)],
        "each vehicle's replaced key, retired on every link at once"
    );
    let rows = gcs.audit_params("fleet.signing.rotate").await;
    assert_eq!(rows.last().unwrap()["compromised"], true);
}

/// An enforced vehicle whose key went missing stays in the table and drops everything: the
/// view says so and an alert stands. Enforcement never fails open.
#[tokio::test]
async fn an_enforced_vehicle_whose_key_is_missing_stays_enforced() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.sign("stage", &site).await;
    gcs.sign("enforce", &site).await;
    let path = gcs.dir.path().join("gcs-secrets.json");
    let gcs = {
        let text = std::fs::read_to_string(&path).unwrap();
        let mut file: Value = serde_json::from_str(&text).unwrap();
        file.as_object_mut()
            .unwrap()
            .remove("secret://mavlink/vehicle-2")
            .expect("the key was there");
        std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        gcs.restart().await
    };
    assert_eq!(
        gcs.links.signing(2),
        Some(ops_api::VehicleSigning::KeyMissing)
    );
    assert!(gcs.links.entry(1).is_some_and(|keys| keys.enforce_inbound));
    let view = gcs.view(2).await;
    assert_eq!(
        (view["enforce"].clone(), view["key_missing"].clone()),
        (json!(true), json!(true))
    );
    assert_eq!(
        gcs.signings.standing_alerts(),
        [(Sysid::new(2).unwrap(), fleet_config::ALERT_KEY_MISSING)]
    );
}
