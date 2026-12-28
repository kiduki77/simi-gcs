//! The assistant as this server runs it. The provider CLIs run in the operator's desktop shell
//! (G7-04), reached over the shell's bridge pipe. Both adapters share one connection; while the
//! shell does not answer, every provider says so and a turn finds no provider.

use std::sync::Arc;
use std::time::SystemTime;

use assistant::shell::{ClaudeCode, Codex, McpTarget, ShellBridge};
use assistant::{Assistant, Providers};
use simi_secrets::Secrets;
use simi_store::Store;

use crate::config::GcsConfig;

/// Where this server serves the MCP route a bridged CLI calls.
pub fn mcp_target(config: &GcsConfig) -> McpTarget {
    McpTarget {
        listen: config.listen,
        http_port: config.http_port,
    }
}

pub fn assistant(store: Store, secrets: Secrets, mcp: McpTarget) -> Assistant {
    let bridge = ShellBridge::installed(mcp);
    Assistant::new(
        store,
        secrets,
        Providers {
            claude_code: Arc::new(ClaudeCode::new(Arc::clone(&bridge))),
            codex: Arc::new(Codex::new(bridge)),
        },
        Arc::new(SystemTime::now),
    )
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex, OnceLock};

    use assistant::{
        Assistant, BoxFuture, ImageMediaType, MCP_PATH, Provider, ProviderAnswer, ProviderFailure,
        ProviderRequest, ProviderStatus, Providers, RawAnswer, TurnImage,
    };
    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode, header};
    use ops_api::Stamp;
    use serde_json::{Value, json};
    use simi_secrets::Secret;
    use tower::ServiceExt;

    use crate::assembly::stream::tests::{
        Served, call, fleet_of, login, observed_vehicle, serve_with,
    };

    /// Sends the MCP messages it is given during its answer, as a provider's CLI would, and
    /// keeps the replies.
    #[derive(Default)]
    struct Prober {
        router: OnceLock<Router>,
        script: Mutex<Vec<Value>>,
        replies: Mutex<Vec<Value>>,
        /// The answer to give once the messages are sent.
        answer: Mutex<RawAnswer>,
        /// Every request it was asked.
        seen: Mutex<Vec<ProviderRequest>>,
    }

    impl Prober {
        /// Runs `messages` in one turn and returns their replies.
        async fn turn(
            &self,
            router: &Router,
            cookie: &str,
            conversation: &mut Option<String>,
            messages: Vec<Value>,
        ) -> Vec<Value> {
            self.answered(router, cookie, conversation, messages)
                .await
                .0
        }

        /// Runs `messages` in one turn and returns their replies and the turn's reply.
        async fn answered(
            &self,
            router: &Router,
            cookie: &str,
            conversation: &mut Option<String>,
            messages: Vec<Value>,
        ) -> (Vec<Value>, Value) {
            *self.script.lock().unwrap() = messages;
            let (status, _, reply) = call(
                router,
                "POST",
                "/api/assistant/v1/turns",
                Some(cookie),
                Some(json!({
                    "utterance": "기체 목록 보여 줘",
                    "conversation_id": conversation,
                    "utc_offset_minutes": 540,
                    "context": { "route": "/gcs/ops", "sysid": null, "sortie": null },
                })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            *conversation = reply["conversation_id"].as_str().map(str::to_owned);
            (std::mem::take(&mut *self.replies.lock().unwrap()), reply)
        }
    }

    impl Provider for Prober {
        fn status<'a>(&'a self, _: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
            Box::pin(async { ProviderStatus::Ready })
        }

        fn answer<'a>(
            &'a self,
            request: ProviderRequest,
            _: Option<Secret>,
        ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
            self.seen.lock().unwrap().push(request.clone());
            Box::pin(async move {
                let credential = request.tools.expect("tools are on").credential;
                let script = std::mem::take(&mut *self.script.lock().unwrap());
                for message in script {
                    let request = Request::post(MCP_PATH)
                        .header(header::HOST, "localhost")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(
                            header::AUTHORIZATION,
                            format!("Bearer {}", credential.expose()),
                        )
                        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50_001))))
                        .body(Body::from(message.to_string()))
                        .unwrap();
                    let router = self.router.get().unwrap().clone();
                    let response = router.oneshot(request).await.unwrap();
                    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    self.replies
                        .lock()
                        .unwrap()
                        .push(serde_json::from_slice(&bytes).unwrap());
                }
                Ok(ProviderAnswer {
                    model: "probe".to_owned(),
                    answer: self.answer.lock().unwrap().clone(),
                })
            })
        }
    }

    /// The one vehicle the test fleet has, registered and on a link.
    const SYSID: u8 = 3;

    /// Tools that answer this server with an error, and the error. Each needs data a new server
    /// has not got: a part, model, profile, run or survey run by id, a paired vehicle, a removable drive, parameter metadata, a V-World key, or a map query the filled-in arguments do not make.
    const MAY_FAIL: &[(&str, &str)] = &[
        ("catalog_get_part", "part_not_found"),
        // No capability cache in the probe server.
        ("fleet_ai_status", "vehicle_facts_unavailable"),
        ("fleet_approval_view", "unknown_model"),
        ("fleet_compatibility", "unknown_model"),
        ("fleet_evidence_detail", "unknown_model"),
        ("fleet_get", "unknown_model"),
        ("fleet_get_job", "unknown_job"),
        ("fleet_get_rollout", "unknown_rollout"),
        ("fleet_get_rtk", "rtk_profile_not_found"),
        ("fleet_get_site", "site_profile_not_found"),
        ("fleet_get_work_profile", "work_profile_not_found"),
        ("fleet_param_compare", "params_not_loaded"),
        ("fleet_param_metadata", "metadata_unavailable"),
        ("fleet_revoke_preview", "unknown_model"),
        ("fleet_roi_preview", "work_profile_not_found"),
        ("fleet_rollback_preview", "unknown_rollout"),
        ("fleet_run_get", "unknown_run"),
        ("fleet_vehicle_ai", "vehicle_facts_unavailable"),
        ("fleet_vehicle_ai_logs", "vehicle_facts_unavailable"),
        ("fleet_work_profile_revisions", "work_profile_not_found"),
        ("ops_field_analysis", "sortie_not_held"),
        ("ops_flown_plan", "sortie_not_held"),
        ("ops_get_lineage", "invalid_lineage_node"),
        ("ops_get_survey_run", "survey_run_not_found"),
        ("ops_identity_alert", "device_not_paired"),
        // No vehicle has armed in the probe server.
        ("ops_in_flight_analysis", "in_flight_analysis_not_found"),
        ("ops_list_captures", "device_not_paired"),
        ("ops_list_features", "spatial_invalid_query"),
        ("ops_patrol_compare", "invalid_route_key"),
        ("ops_patrol_run", "invalid_route_key"),
        ("ops_patrol_runs", "invalid_route_key"),
        ("ops_search_places", "basemap_search_failed"),
        ("ops_sortie_calendar", "invalid_query"),
        ("ops_sortie_channel", "sortie_not_held"),
        ("ops_sortie_inefficiency", "sortie_not_held"),
        ("ops_sortie_judgment", "sortie_not_held"),
        ("ops_sortie_tracks", "sortie_keys_empty"),
        ("ops_sortie_view", "sortie_not_held"),
        ("ops_terrain_clearance", "sortie_not_held"),
        ("ops_vehicle_diagnostics", "device_not_paired"),
        ("ops_vehicle_sorties", "device_not_paired"),
        // No removable drive in the probe server.
        ("platform_get_model_files", "drive_not_removable"),
    ];

    /// A server whose fleet is vehicle [`SYSID`], registered, with one saved mission, its admin's
    /// cookie, and the prober as its provider with tools on. Returns the mission's key too.
    async fn probed() -> (Arc<Prober>, Served, String, String) {
        let prober = Arc::new(Prober::default());
        let served = serve_with(
            Arc::new(fleet_of([observed_vehicle(SYSID, Stamp::now())])),
            |store, secrets| {
                let provider: Arc<dyn Provider> = prober.clone();
                Assistant::new(
                    store,
                    secrets,
                    Providers {
                        claude_code: Arc::clone(&provider),
                        codex: provider,
                    },
                    Arc::new(std::time::SystemTime::now),
                )
            },
        )
        .await;
        prober.router.set(served.router.clone()).ok().unwrap();
        let cookie = login(&served.router).await;
        let ok = |(status, _, body): (StatusCode, Option<String>, Value)| {
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        };
        ok(call(
            &served.router,
            "PATCH",
            &format!("/api/fleet/v1/vehicles/{SYSID}"),
            Some(&cookie),
            Some(json!({ "name": "KARI-3" })),
        )
        .await);
        let alt = json!({ "m": 30.0, "frame": "relative" });
        let mission = ok(call(
            &served.router,
            "POST",
            "/api/ops/v1/missions",
            Some(&cookie),
            Some(json!({ "folder": null, "plan": {
                "version": 1, "name": "patrol", "fences": [], "safety": {}, "lanes": [],
                "head": [
                    { "id": "t", "item": { "kind": "takeoff", "alt": alt } },
                    { "id": "w", "item": { "kind": "waypoint",
                        "at": { "lat_deg": 36.351, "lon_deg": 127.381 },
                        "alt": alt, "hold_s": 0.0, "accept_radius_m": 0.0 } },
                ],
                "tail": [{ "id": "end", "item": { "kind": "rtl" } }],
            } })),
        )
        .await);
        let mut settings = ok(call(
            &served.router,
            "GET",
            "/api/assistant/v1/settings",
            Some(&cookie),
            None,
        )
        .await);
        settings["enabled"]["claude_code"] = json!(true);
        settings["routes"]["lookup"]["tools"] = json!(true);
        ok(call(
            &served.router,
            "PUT",
            "/api/assistant/v1/settings",
            Some(&cookie),
            Some(settings),
        )
        .await);
        let key = mission["key"].as_str().unwrap().to_owned();
        (prober, served, cookie, key)
    }

    /// Arguments for each call of `tool`: every required parameter filled, `sysid` with the
    /// fleet's vehicle, `key` with the saved mission, one call per value of a parameter that
    /// lists its values.
    fn arguments(tool: &Value, mission: &str) -> Vec<Value> {
        let schema = &tool["inputSchema"];
        let mut calls = vec![json!({})];
        for name in schema["required"].as_array().into_iter().flatten() {
            let name = name.as_str().unwrap();
            let property = &schema["properties"][name];
            let values = match property["enum"].as_array() {
                Some(values) => values.clone(),
                None if name == "sysid" => vec![json!(SYSID)],
                None if name == "key" => vec![json!(mission)],
                None if matches!(property["type"].as_str(), Some("integer" | "number")) => {
                    vec![json!(1)]
                }
                None => vec![json!("1")],
            };
            calls = calls
                .into_iter()
                .flat_map(|call| {
                    values.iter().map(move |value| {
                        let mut call = call.clone();
                        call[name] = value.clone();
                        call
                    })
                })
                .collect();
        }
        calls
    }

    fn tools_call(id: usize, name: &Value, arguments: &Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments } })
    }

    /// Every Read tool an admin is offered (a card tool, which takes a `basis`, only drafts),
    /// called against a server whose root is an absolute
    /// path. Every tool but those in [`MAY_FAIL`] answers with rows, and no result carries that
    /// path, so no account name reaches a provider. Asked about sysid 77, which is no vehicle, no
    /// tool that takes a sysid answers with a row that holds 77 as a sysid, and no leaf of what
    /// they answered becomes a card of vehicle 77.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_tool_result_carries_the_absolute_root() {
        let (prober, served, cookie, mission) = probed().await;
        let root = served.dir.path();
        assert!(root.is_absolute());
        let marker = root.file_name().unwrap().to_str().unwrap();

        let mut conversation = None;
        let listed = prober
            .turn(
                &served.router,
                &cookie,
                &mut conversation,
                vec![json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/list" })],
            )
            .await;
        let tools: Vec<Value> = listed[0]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["inputSchema"]["properties"].get("basis").is_none())
            .cloned()
            .collect();
        assert!(tools.len() > 40, "{} tools", tools.len());
        let mut calls = Vec::new();
        let mut strangers = Vec::new();
        for tool in &tools {
            for arguments in arguments(tool, &mission) {
                if arguments.get("sysid").is_some() {
                    let mut stranger = arguments.clone();
                    stranger["sysid"] = json!(77);
                    strangers.push(tools_call(strangers.len() + 1, &tool["name"], &stranger));
                }
                calls.push(tools_call(calls.len() + 1, &tool["name"], &arguments));
            }
        }
        let mut results = Vec::new();
        for batch in calls.chunks(assistant::MAX_CALLS_PER_TURN) {
            let replies = prober
                .turn(&served.router, &cookie, &mut conversation, batch.to_vec())
                .await;
            assert_eq!(replies.len(), batch.len());
            results.extend(batch.iter().zip(replies).map(|(call, reply)| {
                let text = reply["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                (call["params"]["name"].as_str().unwrap().to_owned(), text)
            }));
        }

        let mut failed = Vec::new();
        for (name, text) in &results {
            let result: Value = serde_json::from_str(text).unwrap();
            match result["error"].as_str() {
                Some(code) => failed.push((name.clone(), code.to_owned())),
                None => assert!(result["rows"].is_array(), "{name}: {text}"),
            }
        }
        failed.sort_unstable();
        failed.dedup();
        let failed: Vec<(&str, &str)> = failed
            .iter()
            .map(|(name, code)| (name.as_str(), code.as_str()))
            .collect();
        assert_eq!(
            failed, MAY_FAIL,
            "only tools that need data this server has not got answer with an error"
        );
        let leaks: Vec<&(String, String)> = results
            .iter()
            .filter(|(_, text)| text.contains(marker))
            .collect();
        assert!(
            leaks.is_empty(),
            "the root {} leaked: {leaks:#?}",
            root.display()
        );

        let regions_call = tools_call(1, &json!("ops_list_basemap_regions"), &json!({}));
        let regions = prober
            .turn(
                &served.router,
                &cookie,
                &mut conversation,
                vec![regions_call.clone()],
            )
            .await;
        let regions: Value =
            serde_json::from_str(regions[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let region = regions["rows"][0]["source_id"].as_str().unwrap().to_owned();
        *prober.answer.lock().unwrap() = serde_json::from_value(json!({
            "reply": "기본 지도 경로는 카드에 있습니다.",
            "facts": [{ "source_id": region, "path": "/path" }],
        }))
        .unwrap();
        let (_, reply) = prober
            .answered(
                &served.router,
                &cookie,
                &mut conversation,
                vec![regions_call],
            )
            .await;
        assert_eq!(
            reply["facts"][0]["value"],
            json!({ "type": "text", "value": "basemap.mbtiles" }),
            "relative to the root, which holds the file here: {reply}"
        );

        let mut answered = Vec::new();
        let mut cited = 0;
        for batch in strangers.chunks(assistant::MAX_CALLS_PER_TURN) {
            *prober.answer.lock().unwrap() = RawAnswer::default();
            let replies = prober
                .turn(&served.router, &cookie, &mut conversation, batch.to_vec())
                .await;
            let mut addresses = Vec::new();
            for (call, reply) in batch.iter().zip(replies) {
                let text = reply["result"]["content"][0]["text"].as_str().unwrap();
                let result: Value = serde_json::from_str(text).unwrap();
                // F-G5-25-unknown-sysid: this route answers for a vehicle that does not exist.
                // Its rows are still cited below, and no card of vehicle 77 may come of them.
                let exempt = call["params"]["name"] == "fleet_vehicle_work_profile";
                if holds_sysid(&result["rows"], 77) && !exempt {
                    answered.push(format!("{}: {text}", call["params"]["name"]));
                }
                for row in result["rows"].as_array().into_iter().flatten() {
                    let source_id = row["source_id"].as_str().unwrap();
                    for path in leaves(&row["fields"], String::new()) {
                        addresses.push(json!({ "source_id": source_id, "path": path }));
                    }
                }
            }
            for chunk in addresses.chunks(24) {
                *prober.answer.lock().unwrap() =
                    serde_json::from_value(json!({ "reply": null, "facts": chunk })).unwrap();
                let (_, reply) = prober
                    .answered(&served.router, &cookie, &mut conversation, batch.to_vec())
                    .await;
                cited += chunk.len();
                for card in reply["facts"].as_array().unwrap() {
                    assert_ne!(card["vehicle"], 77, "a card of vehicle 77: {card}");
                }
            }
        }
        assert!(
            answered.is_empty(),
            "answered for a vehicle that does not exist: {answered:#?}"
        );
        assert!(cited > 0, "the strangers' rows were cited");
    }

    /// The JSON Pointer of every scalar leaf under `value`.
    fn leaves(value: &Value, at: String) -> Vec<String> {
        match value {
            Value::Object(fields) => fields
                .iter()
                .flat_map(|(key, value)| {
                    leaves(
                        value,
                        format!("{at}/{}", key.replace('~', "~0").replace('/', "~1")),
                    )
                })
                .collect(),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .flat_map(|(i, value)| leaves(value, format!("{at}/{i}")))
                .collect(),
            Value::Null => Vec::new(),
            _ => vec![at],
        }
    }

    /// Whether a field named `sysid`, `sysids` or `*_sysid` anywhere in `value` holds `sysid`.
    fn holds_sysid(value: &Value, sysid: u64) -> bool {
        match value {
            Value::Array(items) => items.iter().any(|item| holds_sysid(item, sysid)),
            Value::Object(fields) => fields.iter().any(|(name, value)| {
                let named = name == "sysid" || name == "sysids" || name.ends_with("_sysid");
                let held = match value {
                    Value::Array(items) => items.iter().any(|item| item.as_u64() == Some(sysid)),
                    other => other.as_u64() == Some(sysid),
                };
                (named && held) || holds_sysid(value, sysid)
            }),
            _ => false,
        }
    }

    /// `fleet_link_signing` once answered 200 with `"sysid": 77` for any 77, and that row made
    /// `{{vehicle:77}}` a vehicle. Now the tool refuses, and the token stays withheld whatever a
    /// tool answers, because the fleet is {3}.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_token_for_a_vehicle_the_gcs_does_not_have_is_withheld() {
        let (prober, served, cookie, _) = probed().await;
        *prober.answer.lock().unwrap() = serde_json::from_value(json!({
            "reply": "{{vehicle:77}}는 서명 중입니다.", "facts": [], "guesses": [],
            "next_checks": ["{{vehicle:3}}은 정상입니다."],
        }))
        .unwrap();
        let (replies, reply) = prober
            .answered(
                &served.router,
                &cookie,
                &mut None,
                vec![tools_call(
                    1,
                    &json!("fleet_link_signing"),
                    &json!({ "sysid": 77 }),
                )],
            )
            .await;
        let text = replies[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap()["error"],
            "unknown_vehicle",
            "{text}"
        );
        assert_eq!(reply["reply"], Value::Null, "{reply}");
        assert_eq!(reply["withheld"], json!({ "reason": "unknown_vehicle" }));
        assert_eq!(reply["next_checks"], json!(["3번 기체는 정상입니다."]));
    }

    /// The fleet the assistant reads at turn start carries the registry's names, so a vehicle's
    /// registered name is withheld in prose. Its token still shows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_registered_name_is_withheld_in_prose() {
        let (prober, served, cookie, _) = probed().await;
        let (status, _, body) = call(
            &served.router,
            "PATCH",
            &format!("/api/fleet/v1/vehicles/{SYSID}"),
            Some(&cookie),
            Some(json!({ "name": "Hawk" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        for (written, withheld) in [
            ("Hawk 기체는 정상입니다.", Some("plain_vehicle_name")),
            ("hawk는 정상입니다.", Some("plain_vehicle_name")),
            ("{{vehicle:3}}는 정상입니다.", None),
        ] {
            *prober.answer.lock().unwrap() =
                serde_json::from_value(json!({ "reply": written })).unwrap();
            let (_, reply) = prober
                .answered(&served.router, &cookie, &mut None, Vec::new())
                .await;
            match withheld {
                Some(reason) => {
                    assert_eq!(reply["reply"], Value::Null, "{written}: {reply}");
                    assert_eq!(reply["withheld"], json!({ "reason": reason }), "{written}");
                }
                None => assert_eq!(reply["reply"], "3번 기체는 정상입니다.", "{reply}"),
            }
        }
    }

    /// Every integer field the API documents as Unix milliseconds is shown as an instant, never
    /// as a number of milliseconds.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_unix_millisecond_field_is_an_instant() {
        let (_, served, cookie, _) = probed().await;
        let (status, _, document) = call(
            &served.router,
            "GET",
            "/api/gcs/v1/openapi.json",
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mut keys = std::collections::BTreeSet::new();
        documented_millis(&document, &mut keys);
        assert!(keys.contains("registered_at"), "{keys:?}");
        let missed: Vec<&String> = keys
            .iter()
            .filter(|key| !assistant::is_instant_key(key))
            .collect();
        assert!(
            missed.is_empty(),
            "documented as Unix milliseconds: {missed:?}"
        );
    }

    /// The names of integer properties whose description says Unix milliseconds.
    fn documented_millis(value: &Value, keys: &mut std::collections::BTreeSet<String>) {
        match value {
            Value::Object(fields) => {
                if let Some(Value::Object(properties)) = fields.get("properties") {
                    for (name, property) in properties {
                        let integer = match &property["type"] {
                            Value::String(kind) => kind == "integer",
                            Value::Array(kinds) => kinds.iter().any(|kind| kind == "integer"),
                            _ => false,
                        };
                        let description = property["description"]
                            .as_str()
                            .unwrap_or_default()
                            .to_lowercase();
                        if integer
                            && (description.contains("unix milliseconds")
                                || description.contains("unix time in milliseconds"))
                        {
                            keys.insert(name.clone());
                        }
                    }
                }
                for value in fields.values() {
                    documented_millis(value, keys);
                }
            }
            Value::Array(items) => {
                for item in items {
                    documented_millis(item, keys);
                }
            }
            _ => {}
        }
    }

    /// Every property named `confirm` or `confirm_*` anywhere in `schema`, by where it is.
    fn confirm_properties(schema: &Value, at: &str, found: &mut Vec<String>) {
        match schema {
            Value::Object(fields) => {
                if let Some(Value::Object(properties)) = fields.get("properties") {
                    for name in properties.keys() {
                        if name == "confirm" || name.starts_with("confirm_") {
                            found.push(format!("{at}/properties/{name}"));
                        }
                    }
                }
                for (key, value) in fields {
                    confirm_properties(value, &format!("{at}/{key}"), found);
                }
            }
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    confirm_properties(item, &format!("{at}/{i}"), found);
                }
            }
            _ => {}
        }
    }

    /// G7-03 R20. An admin is offered every tool of the assembled registry: nothing for the
    /// approve route, `fleet_write_param` as a card tool whose body offers no confirmation, and
    /// no card tool under `/api/sim/` (tool names start with their path's domain).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_assembled_registry_cannot_approve() {
        let (prober, served, cookie, _) = probed().await;
        let listed = prober
            .turn(
                &served.router,
                &cookie,
                &mut None,
                vec![json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/list" })],
            )
            .await;
        let tools = listed[0]["result"]["tools"].as_array().unwrap();
        let name = |tool: &Value| tool["name"].as_str().unwrap().to_owned();
        let own: Vec<String> = tools
            .iter()
            .map(name)
            .filter(|name| name.starts_with("assistant_"))
            .collect();
        assert_eq!(
            own,
            ["assistant_get_settings", "assistant_list_providers"],
            "no tool for the approve route"
        );

        let write = tools
            .iter()
            .find(|tool| tool["name"] == "fleet_write_param")
            .unwrap_or_else(|| panic!("fleet_write_param is a card tool"));
        let schema = &write["inputSchema"];
        assert!(
            schema["properties"]["basis"].is_object(),
            "a card tool takes a basis: {schema}"
        );
        assert!(
            schema["properties"]["body"]["properties"]["list_revision"].is_object(),
            "the body is offered, resolved: {schema}"
        );
        let mut found = Vec::new();
        confirm_properties(schema, "", &mut found);
        assert!(
            found.is_empty(),
            "a confirmation is never offered: {found:?}"
        );

        let sim_cards: Vec<String> = tools
            .iter()
            .filter(|tool| tool["inputSchema"]["properties"].get("basis").is_some())
            .map(name)
            .filter(|name| name.starts_with("sim_"))
            .collect();
        assert!(sim_cards.is_empty(), "sim start/stop cards: {sim_cards:?}");
    }

    /// `Cookie: simi_session=admin` is the admin. Any other session has ended.
    struct AdminCookie;

    impl simi_http::Authenticator for AdminCookie {
        fn identify<'a>(
            &'a self,
            headers: &'a axum::http::HeaderMap,
        ) -> simi_http::BoxFuture<'a, Result<Option<simi_http::Actor>, simi_http::ApiError>>
        {
            let admin = headers
                .get(header::COOKIE)
                .and_then(|value| value.to_str().ok())
                == Some("simi_session=admin");
            let actor = admin.then(|| simi_http::Actor::User {
                id: 1,
                username: "admin".to_owned(),
                role: simi_http::Role::Admin,
            });
            Box::pin(async move { Ok(actor) })
        }

        fn session_ended(
            &self,
            _: &simi_http::Actor,
            _: &axum::http::HeaderMap,
        ) -> simi_http::BoxFuture<'static, ()> {
            Box::pin(std::future::pending())
        }
    }

    const PARAM: &str = "WPNAV_SPEED";

    /// A link to vehicle [`SYSID`], whose only parameter is [`PARAM`]. It keeps every write.
    #[derive(Default)]
    struct ParamLink {
        writes: Mutex<Vec<String>>,
    }

    fn reading(value: f32) -> ops_api::ParamReading {
        ops_api::ParamReading {
            name: ops_api::ParamName::new(PARAM).unwrap(),
            value: simi_mavlink::ParamValue::Real(value),
            ty: simi_mavlink::ParamType::Real32,
            index: 0,
            count: 1,
        }
    }

    impl ops_api::LinkControl for ParamLink {
        fn add_link(
            &self,
            _: ops_api::LinkSpec,
        ) -> simi_http::BoxFuture<'_, Result<ops_api::LinkId, ops_api::LinkAdminError>> {
            unreachable!("not used by params")
        }

        fn remove_link(
            &self,
            _: ops_api::LinkId,
        ) -> simi_http::BoxFuture<'_, Result<(), ops_api::LinkAdminError>> {
            unreachable!("not used by params")
        }

        fn link_statuses(&self) -> Vec<ops_api::LinkStatus> {
            Vec::new()
        }

        fn queue_command(
            &self,
            _: ops_api::Sysid,
            _: ops_api::TargetComponent,
            _: simi_mavlink::MavCommand,
            _: ops_api::QueuedBy,
            _: ops_api::EarlierCopies,
        ) -> simi_http::BoxFuture<'_, ops_api::link::CommandAnswer> {
            unreachable!("params never send commands")
        }

        fn stop_resends(
            &self,
            _: ops_api::Sysid,
            _: Option<simi_mavlink::MavCommand>,
        ) -> simi_http::BoxFuture<'_, ()> {
            unreachable!("params never send commands")
        }

        fn read_param(
            &self,
            _: ops_api::Sysid,
            _: ops_api::ParamName,
        ) -> simi_http::BoxFuture<'_, Result<ops_api::ParamReading, ops_api::ParamError>> {
            Box::pin(async { Ok(reading(1000.0)) })
        }

        fn write_param(
            &self,
            _: ops_api::Sysid,
            name: ops_api::ParamName,
            value: f64,
            _: simi_mavlink::ParamType,
        ) -> simi_http::BoxFuture<'_, Result<ops_api::ParamReading, ops_api::ParamError>> {
            self.writes
                .lock()
                .unwrap()
                .push(format!("{}={value}", name.as_str()));
            #[allow(clippy::cast_possible_truncation)]
            let stored = value as f32;
            Box::pin(async move { Ok(reading(stored)) })
        }

        fn fetch_params(
            &self,
            _: ops_api::Sysid,
        ) -> simi_http::BoxFuture<'_, Result<Vec<ops_api::ParamReading>, ops_api::ParamError>>
        {
            Box::pin(async { Ok(vec![reading(1000.0)]) })
        }
    }

    struct ParamFleet {
        fleet: tokio::sync::watch::Sender<ops_api::FleetSnapshot>,
    }

    impl ops_api::VehicleStates for ParamFleet {
        fn snapshot(&self, sysid: ops_api::Sysid) -> Option<Arc<ops_api::VehicleSnapshot>> {
            self.fleet.borrow().get(&sysid).cloned()
        }

        fn subscribe(&self) -> tokio::sync::watch::Receiver<ops_api::FleetSnapshot> {
            self.fleet.subscribe()
        }
    }

    /// Vehicle [`SYSID`] on a live, trusted ArduPilot link, `armed` as told by telemetry.
    fn param_vehicle(armed: ops_api::Armed, epoch: ops_api::LinkEpoch) -> ops_api::VehicleSnapshot {
        let sysid = ops_api::Sysid::new(SYSID).unwrap();
        let route = ops_api::RouteSummary {
            link: ops_api::LinkId::new(1),
            autopilot_component: 1,
            priority: ops_api::Priority(0),
            signed: false,
        };
        let mut vehicle = ops_api::VehicleSnapshot::unobserved(
            sysid,
            ops_api::VehicleOrigin::Real,
            ops_api::LinkState::Alive {
                route,
                last_heartbeat: Stamp::now(),
            },
            ops_api::IdentityState::Ok,
            ops_api::Availabilities::from_fn(|_| ops_api::Availability::Allowed),
            Stamp::now(),
        );
        vehicle.link_epoch = epoch;
        vehicle.profile = simi_mavlink::Profile::Resolved {
            firmware: simi_mavlink::Firmware::ArduPilot,
        };
        vehicle.armed =
            ops_api::Fresh::observed((armed, ops_api::ArmedBasis::Telemetry), Stamp::now());
        vehicle
    }

    /// G7-03 R19, the plan's 끝. The real parameter write route behind a card: an admin's
    /// approved card for an armed vehicle meets the route's own armed check, and no PARAM_SET
    /// leaves. `serve_with` wires the real link manager, which never loads a list, so this router
    /// holds only the parameter routes over a fake link and the assistant's routes.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_armed_param_write_card_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = simi_store::Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, ::assistant::MIGRATIONS])
            .await
            .unwrap();
        let secrets = simi_secrets::Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
        let link = Arc::new(ParamLink::default());
        let (fleet, _) = tokio::sync::watch::channel(ops_api::FleetSnapshot::default());
        let (_frames, frames_rx) = tokio::sync::broadcast::channel(16);
        let states: Arc<dyn ops_api::VehicleStates> = Arc::new(ParamFleet {
            fleet: fleet.clone(),
        });
        let params =
            fleet_setup::params::Params::spawn(link.clone(), Arc::clone(&states), frames_rx);
        let guard = ops_api::ArmedGuard::new(states, Arc::new(ops_api::SystemClock));
        let writes = fleet_setup::params::ParamWrites::new(params.clone(), guard, store.clone());

        let prober = Arc::new(Prober::default());
        let provider: Arc<dyn Provider> = prober.clone();
        let assistant = Assistant::new(
            store.clone(),
            secrets,
            Providers {
                claude_code: Arc::clone(&provider),
                codex: provider,
            },
            Arc::new(std::time::SystemTime::now),
        );
        let mut settings = assistant.settings().await.unwrap();
        settings.enabled.claude_code = true;
        settings.routes.lookup.tools = true;
        assistant.replace_settings(settings).await.unwrap();
        let api = simi_http::Api::new(simi_http::ApiContext::new(
            store.clone(),
            Arc::new(AdminCookie),
        ))
        .nest("/api/assistant/v1", assistant.routes())
        .nest("/api/fleet/v1", params.routes())
        .nest("/api/fleet/v1", writes.routes());
        let routes: Vec<_> = api.routes().collect();
        let (router, openapi) = api.into_parts();
        assistant.connect_tools(
            ::assistant::ToolRegistry::new(routes, &openapi),
            router.clone(),
        );
        prober.router.set(router.clone()).ok().unwrap();
        let cookie = "simi_session=admin";

        let epoch = ops_api::LinkEpoch::fresh();
        let put = |armed| {
            fleet.send_modify(|snapshot| {
                let mut vehicles = std::collections::BTreeMap::clone(snapshot);
                vehicles.insert(
                    ops_api::Sysid::new(SYSID).unwrap(),
                    Arc::new(param_vehicle(armed, epoch)),
                );
                *snapshot = Arc::new(vehicles);
            });
        };
        put(ops_api::Armed::Disarmed);
        let params_path = format!("/api/fleet/v1/vehicles/{SYSID}/params");
        // No time bound: a list that never loads hangs the test, and the CI job's limit ends it.
        let revision = loop {
            let (status, _, body) = call(&router, "GET", &params_path, Some(cookie), None).await;
            if status == StatusCode::OK
                && body["fetch"]["state"] == "fetched"
                && body["list"].is_object()
            {
                break body["list"]["revision"].clone();
            }
            tokio::task::yield_now().await;
        };
        put(ops_api::Armed::Armed);

        let (replies, _) = prober
            .answered(
                &router,
                cookie,
                &mut None,
                vec![
                    tools_call(1, &json!("fleet_list_params"), &json!({ "sysid": SYSID })),
                    tools_call(
                        2,
                        &json!("fleet_write_param"),
                        &json!({
                            "sysid": SYSID,
                            "body": { "name": PARAM, "value": 500.0, "list_revision": revision },
                            "basis": [{ "source_id": "fleet_list_params#1", "path": "/list/revision" }],
                        }),
                    ),
                ],
            )
            .await;
        let text = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
        let drafted: Value = serde_json::from_str(text).unwrap();
        let card = drafted["card"]
            .as_str()
            .unwrap_or_else(|| panic!("no card was drafted: {text}"));

        let (status, _, outcome) = call(
            &router,
            "POST",
            &format!("/api/assistant/v1/cards/{card}/approve"),
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{outcome}");
        let step = &outcome["steps"][0];
        assert_eq!(step["outcome"], "failed", "{outcome}");
        assert_eq!(step["status"], 409, "{outcome}");
        assert_eq!(step["code"], "vehicle_armed", "{outcome}");
        assert_eq!(step["body"]["params"]["reason"], "armed", "{outcome}");
        assert!(
            link.writes.lock().unwrap().is_empty(),
            "no PARAM_SET reached the vehicle"
        );
    }

    /// A 1x1 PNG.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    fn turn_body(utterance: &str, conversation: &Value) -> Value {
        json!({
            "utterance": utterance,
            "conversation_id": conversation,
            "utc_offset_minutes": 540,
            "context": { "route": "/gcs/missions/survey", "sysid": null, "sortie": null },
        })
    }

    /// G7-07 C1, the plan's 검증 `no_image_sent_without_consent`. The real preferences route
    /// behind the consent: a caller who never consented has an image turn refused before any
    /// provider, and the refused turn leaves nothing in the conversation. Once the caller turns
    /// consent on in their own preferences, the same turn reaches the provider with the image.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_image_sent_without_consent() {
        let (prober, served, cookie, _) = probed().await;
        const SAID: &str = "이 지도 사진에서 측량 구역을 읽어 줘";
        let image_turn = |conversation: &Value| {
            let mut body = turn_body(SAID, conversation);
            body["image"] = json!({ "media_type": "png", "data": PNG });
            body
        };

        let (status, _, first) = call(
            &served.router,
            "POST",
            "/api/assistant/v1/turns",
            Some(&cookie),
            Some(turn_body("기체 목록 보여 줘", &Value::Null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let conversation = first["conversation_id"].clone();

        let (status, _, refused) = call(
            &served.router,
            "POST",
            "/api/assistant/v1/turns",
            Some(&cookie),
            Some(image_turn(&conversation)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
        assert_eq!(
            refused["code"], "external_image_consent_required",
            "{refused}"
        );
        assert_eq!(
            prober.seen.lock().unwrap().len(),
            1,
            "the refused turn reached no provider"
        );

        let (status, _, prefs) = call(
            &served.router,
            "PATCH",
            "/api/auth/v1/me/preferences",
            Some(&cookie),
            Some(json!({ "external_image_consent": true })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{prefs}");
        assert_eq!(prefs["external_image_consent"], true, "{prefs}");

        let (status, _, reply) = call(
            &served.router,
            "POST",
            "/api/assistant/v1/turns",
            Some(&cookie),
            Some(image_turn(&conversation)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let seen = prober.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[1].image,
            Some(TurnImage {
                media_type: ImageMediaType::Png,
                data: PNG.to_owned(),
            })
        );
        let history: Vec<&str> = seen[1].history.iter().map(|m| m.text.as_str()).collect();
        assert!(history.contains(&"기체 목록 보여 줘"), "{history:?}");
        assert!(
            !history.contains(&SAID),
            "the refused turn left nothing in the conversation: {history:?}"
        );
    }

    /// G7-07 S11. The assembled registry: the library's create route is a card tool whose body
    /// is the mission, the planner's start and cancel and the preferences write are no tools,
    /// and no route-made tool takes the survey tools' names.
    #[tokio::test(flavor = "multi_thread")]
    async fn survey_registry_shape() {
        let (prober, served, cookie, _) = probed().await;
        let listed = prober
            .turn(
                &served.router,
                &cookie,
                &mut None,
                vec![json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/list" })],
            )
            .await;
        let tools = listed[0]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        let create = tools
            .iter()
            .find(|tool| tool["name"] == "ops_create_mission")
            .unwrap_or_else(|| panic!("ops_create_mission is a card tool: {names:?}"));
        let schema = &create["inputSchema"];
        assert!(
            schema["properties"]["basis"].is_object(),
            "a card tool takes a basis: {schema}"
        );
        assert!(
            schema["properties"]["body"]["properties"]["plan"].is_object(),
            "the body is the mission: {schema}"
        );
        for absent in [
            "ops_start_survey_run",
            "ops_cancel_survey_run",
            "auth_patch_preferences",
        ] {
            assert!(!names.contains(&absent), "{absent} is a tool: {names:?}");
        }
        assert!(
            names
                .iter()
                .all(|name| !name.starts_with("assistant_survey_")),
            "{names:?}"
        );
        for tool in tools {
            let description = tool["description"].as_str().unwrap();
            assert!(
                !description.contains("PATCH /api/auth/v1/me/preferences"),
                "a tool writes the preferences: {tool}"
            );
        }
    }

    /// GLO-30 off and never fetched: the planner assumes flat ground.
    struct Offline;

    impl ops_mission::terrain::Glo30Remote for Offline {
        fn enabled(&self) -> simi_http::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }

        fn download<'a>(
            &'a self,
            _: &'a str,
            _: &'a std::path::Path,
        ) -> simi_http::BoxFuture<'a, Result<ops_mission::terrain::Download, String>> {
            Box::pin(async { Err("offline".to_owned()) })
        }
    }

    struct NoFences;

    impl ops_mission::http::FenceSource for NoFences {
        fn plan_fences(&self) -> ops_mission::PlanFences {
            ops_mission::PlanFences::Loaded(Vec::new())
        }
    }

    /// A 300 m square at 36.35 N 127.38 E for two vehicles 60 m south of it, 12 m apart.
    fn survey_request() -> Value {
        let (lat, lon) = (36.35, 127.38);
        let (dlat, dlon) = (300.0 / 111_000.0, 300.0 / 89_600.0);
        let point = |lat: f64, lon: f64| json!({ "lat_deg": lat, "lon_deg": lon });
        json!({
            "area": [
                point(lat, lon),
                point(lat, lon + dlon),
                point(lat + dlat, lon + dlon),
                point(lat + dlat, lon),
            ],
            "vehicles": [
                { "name": "alpha", "home": point(lat - 60.0 / 111_000.0, lon + 10.0 / 89_600.0) },
                { "name": "bravo", "home": point(lat - 60.0 / 111_000.0, lon + 22.0 / 89_600.0) },
            ],
            "camera": {
                "label": "Mavic 3E", "sensor_width_mm": 17.3, "sensor_height_mm": 13.0,
                "focal_length_mm": 12.29, "image_width_px": 5280, "image_height_px": 3956,
            },
            "overlap": { "front": 0.75, "side": 0.65 },
            "target_gsd_m_per_px": 0.02,
            "min_alt_m": 20.0,
            "max_alt_m": 120.0,
            "gimbal_pitch_deg": -90.0,
            "cruise_speed_ms": 10.0,
            "objective": "fastest",
            "purpose": "ortho",
            "pattern": { "kind": "parallel" },
            "battery_minutes": null,
            "avoid_zones": [],
        })
    }

    /// G7-07 S10, the plan's 끝. The real planner (flat ground) and the real library behind a
    /// survey turn: the plan call drafts a card, approving it saves the mission through the
    /// library's own plan check, and the saved mission has one lane per vehicle.
    #[tokio::test(flavor = "multi_thread")]
    async fn survey_card_saves_to_library() {
        let dir = tempfile::tempdir().unwrap();
        let store = simi_store::Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[
                simi_http::MIGRATIONS,
                ::assistant::MIGRATIONS,
                ops_mission::MIGRATIONS,
            ])
            .await
            .unwrap();
        let secrets = simi_secrets::Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
        let terrain = ops_mission::terrain::Terrain::new(
            ops_mission::terrain::TerrainConfig::glo30(dir.path().join("terrain")),
            Arc::new(Offline),
        );
        let runs = ops_mission::survey::fleet_run::SurveyRuns::new(Arc::new(terrain), Some(1));
        let library = ops_mission::Library::new(store.clone());

        let prober = Arc::new(Prober::default());
        let provider: Arc<dyn Provider> = prober.clone();
        let assistant = Assistant::new(
            store.clone(),
            secrets,
            Providers {
                claude_code: Arc::clone(&provider),
                codex: provider,
            },
            Arc::new(std::time::SystemTime::now),
        );
        let mut settings = assistant.settings().await.unwrap();
        settings.enabled.claude_code = true;
        settings.routes.lookup.tools = true;
        assistant.replace_settings(settings).await.unwrap();
        assistant.set_survey_wait(Arc::new(|_: std::time::Duration| {
            Box::pin(std::future::pending()) as BoxFuture<'static, ()>
        }));
        let api = simi_http::Api::new(simi_http::ApiContext::new(
            store.clone(),
            Arc::new(AdminCookie),
        ))
        .nest("/api/assistant/v1", assistant.routes())
        .nest(
            "/api/ops/v1",
            ops_mission::library_http::routes(library, Arc::new(NoFences)),
        )
        .nest("/api/ops/v1", ops_mission::survey::fleet_run::routes(runs));
        let routes: Vec<_> = api.routes().collect();
        let (router, openapi) = api.into_parts();
        assistant.connect_tools(
            ::assistant::ToolRegistry::new(routes, &openapi),
            router.clone(),
        );
        prober.router.set(router.clone()).ok().unwrap();
        let cookie = "simi_session=admin";

        // The request plans on its own: a precondition, not the behaviour under test. No time
        // bound: a run that never ends hangs the test, and the CI job's limit ends it.
        let (status, _, run) = call(
            &router,
            "POST",
            "/api/ops/v1/missions/survey/runs",
            Some(cookie),
            Some(survey_request()),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        let run_path = format!(
            "/api/ops/v1/missions/survey/runs/{}",
            run["id"].as_str().unwrap()
        );
        let finished = loop {
            let (_, _, run) = call(&router, "GET", &run_path, Some(cookie), None).await;
            if run["status"] != "running" {
                break run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert_eq!(finished["status"], "done", "{}", finished["rejection"]);

        *prober.script.lock().unwrap() =
            vec![tools_call(1, &json!("assistant_survey_plan"), &json!({}))];
        let mut body = turn_body("측량 계획 세워 줘", &Value::Null);
        body["survey"] = json!({ "request": survey_request(), "mission_name": "자동 측량 시험" });
        let (status, _, reply) = call(
            &router,
            "POST",
            "/api/assistant/v1/turns",
            Some(cookie),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let card = reply["cards"][0]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no card was drafted: {reply}"));

        let (status, _, outcome) = call(
            &router,
            "POST",
            &format!("/api/assistant/v1/cards/{card}/approve"),
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{outcome}");
        assert_eq!(outcome["steps"][0]["outcome"], "applied", "{outcome}");

        let (status, _, list) =
            call(&router, "GET", "/api/ops/v1/missions", Some(cookie), None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let missions = list["missions"].as_array().unwrap();
        assert_eq!(missions.len(), 1, "{list}");
        assert_eq!(missions[0]["name"], "자동 측량 시험", "{list}");
        let key = missions[0]["key"].as_str().unwrap();
        let (status, _, mission) = call(
            &router,
            "GET",
            &format!("/api/ops/v1/missions/{key}"),
            Some(cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mission}");
        let lanes = mission["plan"]["lanes"].as_array().unwrap();
        assert_eq!(lanes.len(), 2, "one lane per vehicle: {mission}");
    }

    /// G7-06 acceptance tests (frozen), rows A1 and A2: the flight report against the assembled
    /// registry, and against the real query and judgment routes over one held sortie.
    mod flight_report {
        use std::collections::BTreeMap;
        use std::num::NonZeroU64;
        use std::sync::Arc;
        use std::time::Duration;

        use assistant::{Assistant, Provider, Providers, ToolRegistry};
        use axum::Router;
        use axum::body::Body;
        use axum::http::{HeaderMap, Request, StatusCode, header};
        use ops_api::{
            ArmedGuard, FleetSnapshot, Sysid, SystemClock, VehicleSnapshot, VehicleStates,
        };
        use ops_records::archive_io::{ArchivedCamera, ContextPort, FlownPlanAnswer};
        use ops_records::cache::CACHE_FILE;
        use ops_records::clearance::{
            Ground, GroundGrid, GroundSource, SortieTerrain, TerrainTooLarge, TrackBox,
        };
        use ops_records::index::{
            self, ARCHIVE_DIR, Archive, DeviceId, EndReason, IndexedSortie, SortieId, SortieKey,
        };
        use ops_records::judgment::answer::{AreaRow, ReshootCost, SortieJudgment};
        use ops_records::judgment::assembly::judge;
        use ops_records::judgment::inputs::{JudgmentInputs, ReinspectionPlanner};
        use ops_records::judgment::service::{Engine, JudgmentParts, JudgmentPorts, Judgments};
        use ops_records::judgment::vocabulary::Verdict;
        use serde_json::{Map, Value, json};
        use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
        use simi_store::{Durability, Store};
        use tempfile::TempDir;
        use tokio::sync::watch;
        use tower::ServiceExt as _;

        use super::{Prober, probed};
        use crate::assembly::records::{GcsReflights, ReshootPlanner, sortie_cache};
        use crate::assembly::stream::tests::call;

        const REPORTS: &str = "/api/assistant/v1/flight-reports";
        const DEVICE: &str = "dx-0123456789ABCDEF";
        const SORTIE: &str = "3-20261208T101500Z";
        const ARMED: i64 = 1_765_188_900_000;
        const HOUR: Duration = Duration::from_secs(3600);
        /// The judged section's fields copied from the judgment as they are (design section 5).
        const HEADER_KEYS: [&str; 27] = [
            "root_device_id",
            "root_sortie_id",
            "group_sortie_ids",
            "verdict",
            "judged_grade",
            "blocked_capabilities",
            "camera_source",
            "target_gsd_cm",
            "photo_total",
            "usable_photo_total",
            "excluded_photo_total",
            "photo_issue_total",
            "shutters_planned",
            "missed_shutter_total",
            "shutter_seq_gap_total",
            "judged_area_m2",
            "pass_area_m2",
            "warn_area_m2",
            "cannot_judge_area_m2",
            "reshoot_area_m2",
            "not_flown_area_m2",
            "area_total",
            "reshoot_area_total",
            "reshoot_est_flight_min_total",
            "reinspection_flight_total",
            "remaining_reshoot_area_total",
            "remaining_reshoot_area_m2",
        ];
        const COST_KEYS: [&str; 5] = [
            "missed_shutter_total",
            "est_flight_min",
            "est_batteries",
            "remaining_m2",
            "closed",
        ];

        /// A1. The two reads are `Read` tools an operator reaches, the report route is no tool,
        /// and the route is in the served document and in the generated `api-assistant`.
        #[tokio::test(flavor = "multi_thread")]
        async fn flight_report_registry_shape() {
            let (prober, served, admin, _) = probed().await;
            let operator = operator_cookie(&served.router, &admin).await;
            let listed = prober
                .turn(
                    &served.router,
                    &operator,
                    &mut None,
                    vec![json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/list" })],
                )
                .await;
            let tools = listed[0]["result"]["tools"]
                .as_array()
                .unwrap_or_else(|| panic!("not a tool list: {}", listed[0]));
            let names: Vec<&str> = tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            for (name, route) in [
                (
                    "ops_sortie_view",
                    "GET /api/ops/v1/sorties/{device_id}/{sortie_id}\n",
                ),
                (
                    "ops_sortie_judgment",
                    "GET /api/ops/v1/sorties/{device_id}/{sortie_id}/judgment\n",
                ),
            ] {
                let tool = tools
                    .iter()
                    .find(|tool| tool["name"] == name)
                    .unwrap_or_else(|| panic!("an operator reaches {name}: {names:?}"));
                assert!(
                    tool["inputSchema"]["properties"]["basis"].is_null(),
                    "{name} is a Read tool, not a card tool: {tool}"
                );
                assert!(
                    tool["description"].as_str().unwrap().contains(route),
                    "{name} is {route}: {tool}"
                );
            }
            for tool in tools {
                assert!(
                    !tool["description"].as_str().unwrap().contains(REPORTS),
                    "a tool starts a report: {tool}"
                );
            }
            assert!(
                names.iter().all(|name| !name.contains("flight_report")),
                "{names:?}"
            );

            let (status, _, document) = call(
                &served.router,
                "GET",
                "/api/gcs/v1/openapi.json",
                Some(&admin),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                document["paths"][REPORTS]["post"].is_object(),
                "the served document has POST {REPORTS}"
            );
            let generated = std::fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../web/packages/api-assistant/openapi.json"
            ))
            .unwrap();
            let generated: Value = serde_json::from_str(&generated).unwrap();
            assert!(
                generated["paths"][REPORTS]["post"].is_object(),
                "api-assistant has POST {REPORTS}"
            );
        }

        /// An operator account, approved by `admin`, and its session cookie.
        async fn operator_cookie(router: &Router, admin: &str) -> String {
            let password = "operator password 1234";
            let (status, _, body) = call(
                router,
                "POST",
                "/api/auth/v1/signup",
                None,
                Some(
                    json!({ "username": "pilot", "password": password, "name": "pilot",
                    "contact": "x" }),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            let (status, _, directory) =
                call(router, "GET", "/api/auth/v1/users", Some(admin), None).await;
            assert_eq!(status, StatusCode::OK, "{directory}");
            let id = directory["signup_requests"][0]["id"].as_i64().unwrap();
            let (status, _, body) = call(
                router,
                "POST",
                &format!("/api/auth/v1/signup-requests/{id}/approve"),
                Some(admin),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            let (status, cookie, body) = call(
                router,
                "POST",
                "/api/auth/v1/login",
                None,
                Some(json!({ "username": "pilot", "password": password })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            cookie.expect("a session cookie")
        }

        /// The real judgment of a sortie with a reshoot, a warn and a cannot-judge area over it.
        struct ThreeAreas;

        impl Engine for ThreeAreas {
            fn version(&self) -> String {
                "report-engine-1".to_owned()
            }

            fn judge(
                &self,
                inputs: &JudgmentInputs,
                planner: &dyn ReinspectionPlanner,
            ) -> SortieJudgment {
                let mut judgment = judge(inputs, planner);
                let lead = judgment.findings.first().map_or_else(
                    || "finding-1".to_owned(),
                    |finding| {
                        serde_json::to_value(finding).unwrap()["evidence_id"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    },
                );
                let area = |number: u64, verdict, reshoot| AreaRow {
                    device_id: judgment.device_id.clone(),
                    sortie_id: judgment.sortie_id.clone(),
                    evidence_id: format!("area-{number}"),
                    area_m2: 1_000 * number + 7,
                    at_ms: Some(ARMED + 60_000),
                    lead_finding_id: lead.clone(),
                    finding_total: 2,
                    verdict,
                    reshoot,
                };
                let areas = vec![
                    area(
                        1,
                        Verdict::Reshoot,
                        Some(ReshootCost {
                            missed_shutter_total: 3,
                            est_flight_min: Some(4.5),
                            flight_time_reason: None,
                            est_batteries: Some(1),
                            battery_reason: None,
                            remaining_m2: Some(2_400),
                            reinspect: None,
                            closed: Some(false),
                        }),
                    ),
                    area(2, Verdict::Warn, None),
                    area(3, Verdict::CannotJudge, None),
                ];
                judgment.area_total = areas.len();
                judgment.reshoot_area_total = 1;
                judgment.areas = areas;
                judgment
            }
        }

        struct NoContext;

        impl ContextPort for NoContext {
            fn cameras(&self, _: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>> {
                Box::pin(async { None })
            }

            fn flown_plan(&self, _: Sysid, _: i64, _: i64) -> BoxFuture<'_, FlownPlanAnswer> {
                Box::pin(async { FlownPlanAnswer::NoPlan })
            }
        }

        struct Flat;

        fn flat() -> Ground {
            Ground::Known {
                amsl_m: 30.0,
                source: Arc::new(GroundSource {
                    id: "test-dem".to_owned(),
                    name: "Test DEM".to_owned(),
                    resolution_m: Some(5.0),
                    attribution: "test".to_owned(),
                }),
            }
        }

        impl SortieTerrain for Flat {
            fn sources_key(&self) -> BoxFuture<'_, String> {
                Box::pin(async { "dem-1".to_owned() })
            }

            fn surface(
                &self,
                points: Vec<(f64, f64)>,
            ) -> BoxFuture<'_, Result<Vec<Ground>, TerrainTooLarge>> {
                Box::pin(async move { Ok(points.iter().map(|_| flat()).collect()) })
            }

            fn standing(&self, _: (f64, f64)) -> BoxFuture<'_, Result<Ground, TerrainTooLarge>> {
                Box::pin(async { Ok(flat()) })
            }

            fn grid(
                &self,
                bounds: TrackBox,
                _: u32,
            ) -> BoxFuture<'_, Result<GroundGrid, TerrainTooLarge>> {
                Box::pin(async move {
                    Ok(GroundGrid {
                        bounds,
                        cols: 2,
                        rows: 2,
                        heights: vec![flat(); 4],
                    })
                })
            }
        }

        struct NoVehicles(watch::Sender<FleetSnapshot>);

        impl VehicleStates for NoVehicles {
            fn snapshot(&self, _: Sysid) -> Option<Arc<VehicleSnapshot>> {
                None
            }

            fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
                self.0.subscribe()
            }
        }

        /// `Cookie: simi_session=rig` is the operator; no cookie is nobody.
        struct RigAuth;

        impl Authenticator for RigAuth {
            fn identify<'a>(
                &'a self,
                headers: &'a HeaderMap,
            ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
                let operator = headers
                    .get(header::COOKIE)
                    .and_then(|value| value.to_str().ok())
                    == Some("simi_session=rig");
                Box::pin(async move {
                    Ok(operator.then(|| Actor::User {
                        id: 1,
                        username: "operator".to_owned(),
                        role: Role::Operator,
                    }))
                })
            }

            fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
                Box::pin(std::future::pending())
            }
        }

        /// The real query and judgment routes and the assistant over one temporary `gcs.db`.
        struct Rig {
            _dir: TempDir,
            store: Store,
            router: Router,
        }

        impl Rig {
            async fn start() -> Rig {
                let dir = TempDir::new().unwrap();
                let store = Store::open(&dir.path().join("gcs.db")).unwrap();
                store
                    .migrate(&[
                        simi_http::MIGRATIONS,
                        ::assistant::MIGRATIONS,
                        catalog::MIGRATIONS,
                        fleet_registry::MIGRATIONS,
                        ops_mission::MIGRATIONS,
                        ops_records::MIGRATIONS,
                        simi_store::lineage::MIGRATIONS,
                    ])
                    .await
                    .unwrap();
                let (cache, _) = sortie_cache(&dir.path().join(CACHE_FILE)).await.unwrap();
                let vehicles = NoVehicles(watch::channel(Arc::new(BTreeMap::new())).0);
                let mut parts = JudgmentParts::new(JudgmentPorts {
                    index: store.clone(),
                    cache: cache.clone(),
                    archive: Archive::new(dir.path().join(ARCHIVE_DIR)),
                    context: Arc::new(NoContext),
                    terrain: Arc::new(Flat),
                    reflights: Arc::new(GcsReflights(store.clone())),
                    planner: Arc::new(ReshootPlanner),
                    guard: ArmedGuard::new(Arc::new(vehicles), Arc::new(SystemClock)),
                    registered: Arc::new(Vec::new),
                });
                parts.engine = Arc::new(ThreeAreas);
                parts.answer_wait = HOUR;
                let judgments = Judgments::start(parts).await.unwrap();
                let secrets =
                    simi_secrets::Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
                let provider: Arc<dyn Provider> = Arc::new(Prober::default());
                let assistant = Assistant::new(
                    store.clone(),
                    secrets,
                    Providers {
                        claude_code: Arc::clone(&provider),
                        codex: provider,
                    },
                    Arc::new(std::time::SystemTime::now),
                );
                let api = Api::new(ApiContext::new(store.clone(), Arc::new(RigAuth)))
                    .nest("/api/assistant/v1", assistant.routes())
                    .nest(
                        "/api/ops/v1",
                        ops_records::query_routes(store.clone(), cache),
                    )
                    .nest("/api/ops/v1", ops_records::judgment_routes(judgments));
                let routes: Vec<_> = api.routes().collect();
                let (router, openapi) = api.into_parts();
                assistant.connect_tools(ToolRegistry::new(routes, &openapi), router.clone());
                Rig {
                    _dir: dir,
                    store,
                    router,
                }
            }

            async fn hold(&self) {
                let held = IndexedSortie {
                    row: index::SortieIndexRow {
                        key: SortieKey {
                            device: DeviceId::parse(DEVICE).unwrap(),
                            sortie: SortieId::parse(SORTIE).unwrap(),
                        },
                        generation: NonZeroU64::MIN,
                        origin: ops_records::RecordOrigin::Real,
                        sysid: Some(Sysid::new(3).unwrap()),
                        armed_at_ms: Some(ARMED),
                        disarmed_at_ms: Some(ARMED + 600_000),
                        end: EndReason::Disarm,
                        holding: index::Holding::All,
                        archive: index::ArchiveState::Ok,
                    },
                    files: Vec::new(),
                };
                self.store
                    .write(Durability::Normal, move |tx| index::put(tx, &held, 0))
                    .await
                    .unwrap();
            }

            async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
                let response = self.router.clone().oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                )
            }

            /// A real route's answer as the operator, which must be 200.
            async fn get(&self, path: &str) -> Value {
                let (status, body) = self
                    .send(
                        Request::get(path)
                            .header(header::HOST, "localhost")
                            .header(header::COOKIE, "simi_session=rig")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{path}: {body}");
                body
            }
        }

        fn strip_nulls(value: &Value) -> Value {
            match value {
                Value::Object(fields) => Value::Object(
                    fields
                        .iter()
                        .filter(|(_, value)| !value.is_null())
                        .map(|(key, value)| (key.clone(), strip_nulls(value)))
                        .collect(),
                ),
                Value::Array(items) => Value::Array(items.iter().map(strip_nulls).collect()),
                other => other.clone(),
            }
        }

        /// The `sortie` section of a view (design section 5).
        fn expected_sortie(view: &Value) -> Value {
            let sortie = &view["sortie"];
            let mut out = Map::new();
            for key in [
                "device_id",
                "sortie_id",
                "sysid",
                "origin",
                "armed_at_ms",
                "disarmed_at_ms",
                "flight_s",
                "end_reason",
                "holding",
                "archive_state",
            ] {
                out.insert(key.to_owned(), sortie[key].clone());
            }
            Value::Object(out)
        }

        /// The judged section of a judged answer (design section 5): header and areas.
        fn expected_judged(answer: &Value) -> Value {
            let judgment = &answer["judgment"];
            let mut out = Map::new();
            out.insert("state".to_owned(), json!("judged"));
            out.insert(
                "computed_at_ms".to_owned(),
                answer["computed_at_ms"].clone(),
            );
            for key in HEADER_KEYS {
                out.insert(key.to_owned(), judgment[key].clone());
            }
            let findings = judgment["findings"].as_array().unwrap();
            let areas: Vec<Value> = judgment["areas"]
                .as_array()
                .unwrap()
                .iter()
                .map(|area| {
                    let lead = findings
                        .iter()
                        .find(|finding| finding["evidence_id"] == area["lead_finding_id"]);
                    let mut row = Map::new();
                    for key in [
                        "sortie_id",
                        "evidence_id",
                        "verdict",
                        "area_m2",
                        "at_ms",
                        "finding_total",
                    ] {
                        row.insert(key.to_owned(), area[key].clone());
                    }
                    row.insert(
                        "metric".to_owned(),
                        lead.map_or(Value::Null, |finding| finding["metric"].clone()),
                    );
                    if area["verdict"] == "reshoot" {
                        for key in COST_KEYS {
                            row.insert(key.to_owned(), area[key].clone());
                        }
                    }
                    Value::Object(row)
                })
                .collect();
            out.insert("areas".to_owned(), Value::Array(areas));
            Value::Object(out)
        }

        /// A2. The report's judgment header and areas are the real judgment route's, and its
        /// sortie is the real view's.
        #[tokio::test(flavor = "multi_thread")]
        async fn report_reads_the_real_routes() {
            let rig = Rig::start().await;
            rig.hold().await;
            let view = rig
                .get(&format!("/api/ops/v1/sorties/{DEVICE}/{SORTIE}"))
                .await;
            let judgment = rig
                .get(&format!("/api/ops/v1/sorties/{DEVICE}/{SORTIE}/judgment"))
                .await;
            assert_eq!(judgment["state"], "judged", "{judgment}");
            assert_eq!(
                judgment["judgment"]["areas"].as_array().unwrap().len(),
                3,
                "{judgment}"
            );

            let (status, report) = rig
                .send(
                    Request::post(REPORTS)
                        .header(header::HOST, "localhost")
                        .header(header::COOKIE, "simi_session=rig")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "device_id": DEVICE, "sortie_id": SORTIE }).to_string(),
                        ))
                        .unwrap(),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{report}");
            let mut shown = strip_nulls(&report["judgment"]);
            let shown = shown.as_object_mut().unwrap();
            shown.remove("not_flown");
            shown.remove("checks");
            assert_eq!(
                Value::Object(shown.clone()),
                strip_nulls(&expected_judged(&judgment)),
                "the header and areas are the real judgment's"
            );
            assert_eq!(
                strip_nulls(&report["sortie"]),
                strip_nulls(&expected_sortie(&view)),
                "the sortie is the real view's"
            );
        }
    }

    /// The assembled server against the desktop shell's rules (G7-04).
    mod shell_rules {
        use std::io;
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use assistant::shell::{
            ANSWER_SCHEMA, ClaudeCode, Codex, Dial, Dialed, McpTarget, SHELL_EXE, ShellBridge,
        };
        use assistant::{INSTRUCTIONS, ProviderRequest};
        use cli_sandbox::bridge::{
            Allowed, BridgeRequest, Cli, Connection, McpRequest, ServerFrame, Step,
            decode_client_frame, encode_server_frame, plan, read_frame, test_vectors,
        };
        use tokio::io::AsyncWriteExt;

        use super::*;
        use crate::config::GcsConfig;

        /// Windows' limit on a command line, in UTF-16 units.
        const COMMAND_LINE_UNITS: usize = 32_767;

        /// `arg` as Windows quotes it on a command line.
        fn quoted(arg: &str) -> String {
            if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
                return arg.to_owned();
            }
            let mut out = String::from('"');
            let mut backslashes = 0;
            for c in arg.chars() {
                if c == '\\' {
                    backslashes += 1;
                } else {
                    if c == '"' {
                        out.extend(std::iter::repeat_n('\\', backslashes + 1));
                    }
                    backslashes = 0;
                }
                out.push(c);
            }
            out.extend(std::iter::repeat_n('\\', backslashes));
            out.push('"');
            out
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn real_turn_fits_the_shell_rules() {
            assert_eq!(
                cli_sandbox::bridge::MCP_PATH,
                MCP_PATH,
                "the shell lets a CLI reach the route this server serves"
            );
            let (prober, served, cookie, _) = probed().await;
            let listed = prober
                .turn(
                    &served.router,
                    &cookie,
                    &mut None,
                    vec![json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/list" })],
                )
                .await;
            let mut names: Vec<String> = listed[0]["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect();
            names.sort();
            assert!(!names.is_empty());
            assert!(names.len() <= 128, "{} tools", names.len());
            let request: ProviderRequest = prober.seen.lock().unwrap().last().cloned().unwrap();
            let mut sent = request.tools.expect("tools are on").tool_names;
            sent.sort();
            assert_eq!(sent, names, "the turn names exactly the tools it offers");

            let user = "u".repeat(64);
            let run_dir = PathBuf::from(format!(
                r"C:\Users\{user}\AppData\Local\Simi GCS\assistant-runs\run-4294967295-18446744073709551615-340282366920938463463374607431768211455"
            ));
            let claude = BridgeRequest::ClaudeStream {
                model: "claude-sonnet-5-5".to_owned(),
                system: INSTRUCTIONS.to_owned(),
                schema: ANSWER_SCHEMA.to_owned(),
                mcp: Some(McpRequest {
                    url: format!("http://127.0.0.1:8000{MCP_PATH}"),
                    credential: "0123456789abcdef0123456789abcdef".to_owned(),
                    tool_names: names,
                }),
            };
            let planned = plan(&claude, &Allowed { gcs_port: 8000 }, &run_dir)
                .unwrap_or_else(|reason| panic!("the shell refuses the real turn: {reason}"));
            let exe = format!(r"C:\Users\{user}\.local\bin\claude.exe");
            let line: Vec<String> = std::iter::once(exe.as_str())
                .chain(planned.args().iter().map(String::as_str))
                .map(quoted)
                .collect();
            let units = line.join(" ").encode_utf16().count();
            assert!(
                units < COMMAND_LINE_UNITS,
                "{units} UTF-16 units on the command line"
            );
        }

        /// Every log line of this test binary.
        fn captured_logs() -> &'static Mutex<Vec<u8>> {
            static LOGS: OnceLock<&'static Mutex<Vec<u8>>> = OnceLock::new();
            LOGS.get_or_init(|| {
                let logs: &'static Mutex<Vec<u8>> = Box::leak(Box::new(Mutex::new(Vec::new())));
                let subscriber = tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::TRACE)
                    .with_ansi(false)
                    .with_writer(move || LogWriter(logs))
                    .finish();
                tracing::subscriber::set_global_default(subscriber).unwrap();
                logs
            })
        }

        struct LogWriter(&'static Mutex<Vec<u8>>);

        impl io::Write for LogWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                io::Write::write(&mut *self.0.lock().unwrap(), buf)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        fn lines_naming(logs: &Mutex<Vec<u8>>, needle: &str) -> Vec<String> {
            String::from_utf8_lossy(&logs.lock().unwrap())
                .lines()
                .filter(|line| line.contains(needle))
                .map(str::to_owned)
                .collect()
        }

        /// An installed desktop shell: Claude is logged in, Codex is not installed, and every
        /// Claude turn is answered once its prompt is in.
        struct Shell {
            exe: PathBuf,
            frames: Mutex<Vec<Value>>,
            dials: AtomicUsize,
        }

        impl Shell {
            fn opens(&self, op: &str) -> Vec<Value> {
                self.frames
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|frame| frame["t"] == "open" && frame["request"]["op"] == op)
                    .map(|frame| frame["request"].clone())
                    .collect()
            }
        }

        struct ShellDial(Arc<Shell>);

        impl Dial for ShellDial {
            fn dial(&self) -> assistant::BoxFuture<'_, io::Result<Dialed>> {
                Box::pin(async move {
                    self.0.dials.fetch_add(1, Ordering::SeqCst);
                    let (client, server) = tokio::io::duplex(1 << 20);
                    tokio::spawn(serve_shell(Arc::clone(&self.0), server));
                    Ok(Dialed {
                        stream: Box::new(client),
                        server_exe: Some(self.0.exe.clone()),
                    })
                })
            }
        }

        async fn serve_shell(shell: Arc<Shell>, stream: tokio::io::DuplexStream) {
            let (mut reader, mut writer) = tokio::io::split(stream);
            let mut connection = Connection::new("0.1.0", "pilot");
            let mut answering: Vec<u32> = Vec::new();
            let result = json!({ "type": "result", "subtype": "success", "is_error": false,
                "result": "", "structured_output": { "reply": "네.", "facts": [],
                "guesses": [], "next_checks": [] } });
            loop {
                let Ok(Some(body)) = read_frame(&mut reader).await else {
                    return;
                };
                shell
                    .frames
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                let Ok(frame) = decode_client_frame(&body) else {
                    return;
                };
                let mut replies = Vec::new();
                match connection.step(frame, answering.len()) {
                    Step::Reply(frame) => replies.push(frame),
                    Step::Close => return,
                    Step::Start { s, request } => match request {
                        BridgeRequest::Status { cli } => {
                            let index = if cli == Cli::Claude { 0 } else { 1 };
                            let data = test_vectors()["status_results"]["valid"][index].clone();
                            replies.push(ServerFrame::Result { s, data });
                        }
                        BridgeRequest::ClaudeStream { .. } => {
                            answering.push(s);
                            replies.push(ServerFrame::Started {
                                s,
                                cli_version: Some("2.1.326".to_owned()),
                                catalog_sha: None,
                            });
                        }
                        _ => replies.push(ServerFrame::Refused {
                            s,
                            reason: "not_installed".to_owned(),
                        }),
                    },
                    Step::Stdin { s, .. } | Step::CloseStdin { s } | Step::Kill { s } => {
                        if let Some(at) = answering.iter().position(|live| *live == s) {
                            answering.remove(at);
                            replies.push(ServerFrame::Out {
                                s,
                                data: result.to_string(),
                                eol: true,
                            });
                            replies.push(ServerFrame::Exit {
                                s,
                                code: Some(0),
                                killed: false,
                            });
                        }
                    }
                }
                for reply in replies {
                    let bytes = encode_server_frame(&reply).unwrap();
                    if writer.write_all(&bytes).await.is_err() {
                        return;
                    }
                }
            }
        }

        async fn set_tools(router: &axum::Router, cookie: &str, tools: bool) {
            let (status, _, mut settings) = call(
                router,
                "GET",
                "/api/assistant/v1/settings",
                Some(cookie),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{settings}");
            settings["enabled"]["claude_code"] = json!(true);
            for task in ["lookup", "explain", "summary", "image"] {
                settings["routes"][task]["tools"] = json!(tools);
                settings["routes"][task]["provider"] = json!("claude_code");
            }
            let (status, _, body) = call(
                router,
                "PUT",
                "/api/assistant/v1/settings",
                Some(cookie),
                Some(settings),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }

        async fn ask(router: &axum::Router, cookie: &str) -> (StatusCode, Value) {
            let (status, _, reply) = call(
                router,
                "POST",
                "/api/assistant/v1/turns",
                Some(cookie),
                Some(json!({
                    "utterance": "기체 목록 보여 줘",
                    "conversation_id": null,
                    "utc_offset_minutes": 540,
                    "context": { "route": "/gcs/ops", "sysid": null, "sortie": null },
                })),
            )
            .await;
            (status, reply)
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_mcp_url_the_shell_refuses_is_unreachable() {
            let logs = captured_logs();
            let installed = tempfile::tempdir().unwrap();
            let exe = installed.path().join(SHELL_EXE);
            std::fs::write(&exe, b"").unwrap();
            let refused = [
                GcsConfig {
                    http_port: 8001,
                    ..GcsConfig::default()
                },
                GcsConfig {
                    listen: IpAddr::V6(Ipv6Addr::LOCALHOST),
                    ..GcsConfig::default()
                },
                GcsConfig {
                    listen: IpAddr::V4(Ipv4Addr::new(192, 168, 0, 10)),
                    ..GcsConfig::default()
                },
            ];
            for config in refused {
                let shell = Arc::new(Shell {
                    exe: exe.clone(),
                    frames: Mutex::new(Vec::new()),
                    dials: AtomicUsize::new(0),
                });
                let mcp = McpTarget {
                    listen: config.listen,
                    http_port: config.http_port,
                };
                let dial = Arc::new(ShellDial(Arc::clone(&shell)));
                let served = serve_with(
                    Arc::new(fleet_of([observed_vehicle(SYSID, Stamp::now())])),
                    |store, secrets| {
                        let bridge = ShellBridge::new(dial, exe.clone(), mcp);
                        Assistant::new(
                            store,
                            secrets,
                            Providers {
                                claude_code: Arc::new(ClaudeCode::new(Arc::clone(&bridge))),
                                codex: Arc::new(Codex::new(bridge)),
                            },
                            Arc::new(std::time::SystemTime::now),
                        )
                    },
                )
                .await;
                let cookie = login(&served.router).await;
                set_tools(&served.router, &cookie, true).await;
                let logged = lines_naming(logs, "mcp.url").len();

                let (status, error) = ask(&served.router, &cookie).await;
                assert_eq!(
                    status,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{config:?}: {error}"
                );
                assert_eq!(error["code"], "assistant_unreachable", "{config:?}");
                assert_eq!(
                    shell.opens("claude_stream"),
                    Vec::<Value>::new(),
                    "{config:?}: no turn is opened with a URL the shell refuses"
                );
                let named = lines_naming(logs, "mcp.url");
                assert_eq!(named.len(), logged + 1, "{config:?}: {named:?}");

                set_tools(&served.router, &cookie, false).await;
                let (status, reply) = ask(&served.router, &cookie).await;
                assert_eq!(status, StatusCode::OK, "{config:?}: {reply}");
                let opened = shell.opens("claude_stream");
                assert_eq!(opened.len(), 1, "{config:?}");
                assert_eq!(opened[0]["mcp"], Value::Null, "{config:?}");
                assert!(shell.dials.load(Ordering::SeqCst) > 0);
            }
        }
    }
}
