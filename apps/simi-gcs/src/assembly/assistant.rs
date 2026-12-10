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

    use crate::assembly::stream::tests::{call, fleet_of, login, observed_vehicle, serve_with};

    /// Sends the MCP messages it is given during its answer, as a provider's CLI would, and
    /// keeps the replies.
    #[derive(Default)]
    struct Prober {
        router: OnceLock<Router>,
        script: Mutex<Vec<Value>>,
        replies: Mutex<Vec<Value>>,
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
            std::mem::take(&mut *self.replies.lock().unwrap())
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
                    answer: RawAnswer::default(),
                })
            })
        }
    }

    /// Arguments for each call of `tool`: every required parameter filled, one call per value
    /// of a parameter that lists its values.
    fn arguments(tool: &Value) -> Vec<Value> {
        let schema = &tool["inputSchema"];
        let mut calls = vec![json!({})];
        for name in schema["required"].as_array().into_iter().flatten() {
            let name = name.as_str().unwrap();
            let property = &schema["properties"][name];
            let values = match property["enum"].as_array() {
                Some(values) => values.clone(),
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

    /// Every Read tool an admin is offered, called against a server whose root is an absolute
    /// path. No result carries that path, so no account name reaches a provider.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_tool_result_carries_the_absolute_root() {
        let prober = Arc::new(Prober::default());
        let served = serve_with(
            Arc::new(fleet_of([observed_vehicle(3, Stamp::now())])),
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
        let root = served.dir.path();
        assert!(root.is_absolute());
        let marker = root.file_name().unwrap().to_str().unwrap();
        let cookie = login(&served.router).await;
        let (_, _, mut settings) = call(
            &served.router,
            "GET",
            "/api/assistant/v1/settings",
            Some(&cookie),
            None,
        )
        .await;
        settings["enabled"]["claude_code"] = json!(true);
        settings["routes"]["lookup"]["tools"] = json!(true);
        let (status, _, body) = call(
            &served.router,
            "PUT",
            "/api/assistant/v1/settings",
            Some(&cookie),
            Some(settings),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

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
        for tool in &tools {
            for arguments in arguments(tool) {
                calls.push(
                    json!({ "jsonrpc": "2.0", "id": calls.len() + 1, "method": "tools/call",
                    "params": { "name": tool["name"], "arguments": arguments } }),
                );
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

        let leaks: Vec<&(String, String)> = results
            .iter()
            .filter(|(_, text)| text.contains(marker))
            .collect();
        assert!(
            leaks.is_empty(),
            "the root {} leaked: {leaks:#?}",
            root.display()
        );
        let (_, regions) = results
            .iter()
            .find(|(name, _)| name == "ops_list_basemap_regions")
            .unwrap();
        let regions: Value = serde_json::from_str(regions).unwrap();
        assert_eq!(
            regions["rows"][0]["fields"]["path"], "var/basemap.mbtiles",
            "{regions}"
        );
    }
}
