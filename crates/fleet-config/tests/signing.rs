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
