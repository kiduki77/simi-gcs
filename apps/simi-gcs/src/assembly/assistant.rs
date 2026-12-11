//! The assistant as this server runs it. The provider CLIs run in the operator's desktop shell
//! (G7-04), which this server cannot reach yet, so every provider says so: its state is unknown
//! and a turn finds no provider. Nothing pretends a provider is usable.

use std::sync::Arc;
use std::time::SystemTime;

use assistant::{
    Assistant, BoxFuture, Provider, ProviderAnswer, ProviderFailure, ProviderRequest,
    ProviderStatus, Providers,
};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;

struct ShellNotConnected;

impl Provider for ShellNotConnected {
    fn status<'a>(&'a self, _: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        Box::pin(async { ProviderStatus::Unreachable })
    }

    fn answer<'a>(
        &'a self,
        _: ProviderRequest,
        _: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        Box::pin(async { Err(ProviderFailure::Unreachable) })
    }
}

pub fn assistant(store: Store, secrets: Secrets) -> Assistant {
    let shell: Arc<dyn Provider> = Arc::new(ShellNotConnected);
    Assistant::new(
        store,
        secrets,
        Providers {
            claude_code: Arc::clone(&shell),
            codex: shell,
        },
        Arc::new(SystemTime::now),
    )
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex, OnceLock};

    use assistant::{
        Assistant, BoxFuture, MCP_PATH, Provider, ProviderAnswer, ProviderFailure, ProviderRequest,
        ProviderStatus, Providers, RawAnswer,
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
    /// has not got: a part, model, profile or run by id, a paired vehicle, parameter metadata, a V-World key, or a map query the filled-in arguments do not make.
    const MAY_FAIL: &[(&str, &str)] = &[
        ("catalog_get_part", "part_not_found"),
        ("fleet_approval_view", "unknown_model"),
        ("fleet_compatibility", "unknown_model"),
        ("fleet_evidence_detail", "unknown_model"),
        ("fleet_get", "unknown_model"),
        ("fleet_get_rtk", "rtk_profile_not_found"),
        ("fleet_get_site", "site_profile_not_found"),
        ("fleet_get_work_profile", "work_profile_not_found"),
        ("fleet_param_metadata", "metadata_unavailable"),
        ("fleet_roi_preview", "work_profile_not_found"),
        ("fleet_run_get", "unknown_run"),
        ("fleet_work_profile_revisions", "work_profile_not_found"),
        ("ops_identity_alert", "device_not_paired"),
        ("ops_list_captures", "device_not_paired"),
        ("ops_list_features", "spatial_invalid_query"),
        ("ops_search_places", "basemap_search_failed"),
        ("ops_sortie_calendar", "invalid_query"),
        ("ops_sortie_tracks", "sortie_keys_empty"),
        ("ops_sortie_view", "sortie_not_held"),
        ("ops_vehicle_diagnostics", "device_not_paired"),
        ("ops_vehicle_sorties", "device_not_paired"),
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

    /// Every Read tool an admin is offered, called against a server whose root is an absolute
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
        let tools = listed[0]["result"]["tools"].as_array().unwrap().clone();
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
}
