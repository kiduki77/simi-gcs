//! Claude Code: one `claude -p` stream-json process a turn. The turn is one user line; the answer
//! is the `structured_output` of the `result` line, held to [`ANSWER_SCHEMA`].

use std::collections::HashSet;
use std::sync::Arc;

use cli_sandbox::bridge::{BridgeRequest, Cli};
use serde_json::{Value, json};
use simi_secrets::Secret;

use super::{ANSWER_SCHEMA, Ended, Output, ShellBridge, prompt_document, turn_tools};
use crate::provider::{
    BoxFuture, ImageMediaType, Provider, ProviderAnswer, ProviderFailure, ProviderRequest,
    ProviderStatus, RawAnswer,
};
use crate::settings::TaskKind;

/// The model of a text task when the settings name none.
const TEXT_MODEL: &str = "claude-sonnet-5-5";
/// The model of the image task when the settings name none.
const IMAGE_MODEL: &str = "claude-opus-5-5";

pub struct ClaudeCode {
    bridge: Arc<ShellBridge>,
}

impl ClaudeCode {
    pub fn new(bridge: Arc<ShellBridge>) -> ClaudeCode {
        ClaudeCode { bridge }
    }

    async fn turn(&self, request: ProviderRequest) -> Result<ProviderAnswer, ProviderFailure> {
        let mcp = match &request.tools {
            Some(tools) => Some(
                self.bridge
                    .mcp_request(tools)
                    .ok_or(ProviderFailure::Unreachable)?,
            ),
            None => None,
        };
        let model = match &request.model {
            Some(model) => model.as_str(),
            None if request.task == TaskKind::Image => IMAGE_MODEL,
            None => TEXT_MODEL,
        }
        .to_owned();
        let allowed: HashSet<String> = turn_tools(&request)
            .iter()
            .map(|name| format!("mcp__gcs__{name}"))
            .collect();
        let open = BridgeRequest::ClaudeStream {
            model: model.clone(),
            system: request.instructions.to_owned(),
            schema: ANSWER_SCHEMA.to_owned(),
            mcp,
        };
        let mut stream = self
            .bridge
            .open(open)
            .await
            .ok_or(ProviderFailure::Unreachable)?;
        stream.started().await?;
        stream.send_all(&user_line(&request));

        let mut result = None;
        let mut output = Output::default();
        let ended = output
            .read(&mut stream, |line| {
                let Ok(doc) = serde_json::from_str::<Value>(line) else {
                    return Ok(());
                };
                if let Some(name) = foreign_tool(&doc, &allowed) {
                    tracing::warn!(
                        tool = name,
                        "claude called a tool outside this turn's tools"
                    );
                    return Err(ProviderFailure::BadAnswer);
                }
                if doc["type"] == "result" {
                    result = Some(doc);
                }
                Ok(())
            })
            .await?;
        let code = match ended {
            Ended::Exited(code) => code,
            Ended::LineTooLong => return Err(ProviderFailure::BadAnswer),
            Ended::Refused(failure) => return Err(failure),
        };
        let Some(result) = result else {
            return Err(failure_of(&output.stderr));
        };
        if result["is_error"] == true || code != Some(0) {
            let text = result["result"]
                .as_str()
                .filter(|text| !text.is_empty())
                .unwrap_or(&output.stderr);
            return Err(failure_of(text));
        }
        let answer = result
            .get("structured_output")
            .cloned()
            .and_then(|structured| serde_json::from_value::<RawAnswer>(structured).ok())
            .ok_or_else(|| {
                tracing::warn!("claude's result holds no answer of the schema");
                ProviderFailure::BadAnswer
            })?;
        Ok(ProviderAnswer { model, answer })
    }
}

impl Provider for ClaudeCode {
    fn status<'a>(&'a self, _key: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        Box::pin(self.bridge.status(Cli::Claude))
    }

    fn answer<'a>(
        &'a self,
        request: ProviderRequest,
        _key: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        Box::pin(self.turn(request))
    }
}

/// The one stream-json line of the turn: the image, when there is one, then the document.
fn user_line(request: &ProviderRequest) -> String {
    let mut content = Vec::new();
    if let Some(image) = &request.image {
        let media_type = match image.media_type {
            ImageMediaType::Png => "image/png",
            ImageMediaType::Jpeg => "image/jpeg",
        };
        content.push(json!({ "type": "image", "source": {
            "type": "base64", "media_type": media_type, "data": image.data,
        } }));
    }
    content.push(json!({ "type": "text", "text": prompt_document(request, false).to_string() }));
    let line = json!({ "type": "user", "message": { "role": "user", "content": content } });
    format!("{line}\n")
}

/// The name of a tool the line calls that is not one of `allowed`.
fn foreign_tool<'a>(doc: &'a Value, allowed: &HashSet<String>) -> Option<&'a str> {
    if doc["type"] != "assistant" {
        return None;
    }
    doc["message"]["content"]
        .as_array()?
        .iter()
        .filter(|part| part["type"] == "tool_use")
        .map(|part| part["name"].as_str().unwrap_or(""))
        .find(|name| !allowed.contains(*name))
}

/// What a Claude error means. Only its class is logged, never its text.
fn failure_of(text: &str) -> ProviderFailure {
    let text = text.to_lowercase();
    if text.contains("limit") {
        tracing::info!(class = "rate_limited", "claude gave no answer");
        return ProviderFailure::RateLimited;
    }
    let login = ["log in", "login", "auth", "credential", "sign in", "signin"];
    let class = if login.iter().any(|word| text.contains(word)) {
        "not_logged_in"
    } else {
        "cli_error"
    };
    tracing::info!(class, "claude gave no answer");
    ProviderFailure::Unreachable
}
