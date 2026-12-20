//! Codex: one `codex exec` process a turn. Before it, `codex debug prompt-input` shows which tools
//! the model would see with the same model, catalog and MCP server; a tool outside this turn's
//! gcs tools, or anything the check cannot read, stops the turn. The exec must then run the same
//! CLI version and catalog as the check.

use std::collections::HashSet;
use std::sync::Arc;

use cli_sandbox::bridge::{BridgeRequest, Cli, McpRequest};
use serde_json::Value;
use simi_secrets::Secret;

use super::{ANSWER_SCHEMA, Ended, Output, ShellBridge, prompt_document, turn_tools};
use crate::provider::{
    BoxFuture, Provider, ProviderAnswer, ProviderFailure, ProviderRequest, ProviderStatus,
    RawAnswer,
};

/// The model when the settings name none.
const DEFAULT_MODEL: &str = "gpt-5.6-terra";
/// Codex's own tools for reading the resources of its MCP servers. Only the gcs server is
/// configured, so they reach nothing else.
const MCP_RESOURCE_TOOLS: [&str; 3] = [
    "functions.list_mcp_resources",
    "functions.list_mcp_resource_templates",
    "functions.read_mcp_resource",
];
const LIMIT_CODES: [&str; 3] = [
    "rate_limit_exceeded",
    "usage_limit_reached",
    "insufficient_quota",
];

pub struct Codex {
    bridge: Arc<ShellBridge>,
}

/// The CLI version and catalog digest a process ran with.
type Build = (Option<String>, Option<String>);

impl Codex {
    pub fn new(bridge: Arc<ShellBridge>) -> Codex {
        Codex { bridge }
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
        let model = request
            .model
            .as_ref()
            .map_or(DEFAULT_MODEL, |model| model.as_str())
            .to_owned();
        let tools: HashSet<&str> = turn_tools(&request).iter().map(String::as_str).collect();
        let checked = self.check_isolation(&model, mcp.clone(), &tools).await?;

        let open = BridgeRequest::CodexExec {
            model: model.clone(),
            mcp,
        };
        let mut stream = self
            .bridge
            .open(open)
            .await
            .ok_or(ProviderFailure::Unreachable)?;
        if stream.started().await? != checked {
            tracing::warn!("codex changed between its tool check and its turn");
            return Err(ProviderFailure::Unreachable);
        }
        stream.send_all(&prompt(&request));

        let mut events = Events::default();
        let mut output = Output::default();
        let ended = output.read(&mut stream, |line| events.read(line)).await?;
        let code = match ended {
            Ended::Exited(code) => code,
            Ended::LineTooLong => return Err(ProviderFailure::BadAnswer),
            Ended::Refused(failure) => return Err(failure),
        };
        if code != Some(0) || (events.failure.is_some() && events.last_message.is_none()) {
            return Err(failure_of(
                events.failure.as_deref().unwrap_or(&output.stderr),
            ));
        }
        let answer = events
            .last_message
            .as_deref()
            .and_then(answer_of)
            .ok_or_else(|| {
                tracing::warn!("codex's last message is no answer of the schema");
                ProviderFailure::BadAnswer
            })?;
        Ok(ProviderAnswer { model, answer })
    }

    /// Runs the tool check and gives the build it checked.
    async fn check_isolation(
        &self,
        model: &str,
        mcp: Option<McpRequest>,
        tools: &HashSet<&str>,
    ) -> Result<Build, ProviderFailure> {
        let with_mcp = mcp.is_some();
        let probe = BridgeRequest::CodexProbe {
            model: model.to_owned(),
            mcp,
        };
        let mut stream = self
            .bridge
            .open(probe)
            .await
            .ok_or(ProviderFailure::Unreachable)?;
        let build = stream.started().await?;
        let mut shown = String::new();
        let mut output = Output::default();
        let ended = output
            .read(&mut stream, |line| {
                shown.push_str(line);
                shown.push('\n');
                Ok(())
            })
            .await?;
        let visible = match ended {
            Ended::Exited(Some(0)) => visible_tools(&shown),
            _ => None,
        };
        let Some(visible) = visible else {
            tracing::warn!("codex's tool check gave nothing it could read");
            return Err(ProviderFailure::Unreachable);
        };
        let allowed = |name: &String| {
            with_mcp
                && (MCP_RESOURCE_TOOLS.contains(&name.as_str())
                    || name
                        .strip_prefix("mcp__gcs.")
                        .is_some_and(|tool| tools.contains(tool)))
        };
        if let Some(extra) = visible.iter().find(|name| !allowed(name)) {
            tracing::warn!(
                tool = extra,
                "codex would see a tool outside this turn's tools"
            );
            return Err(ProviderFailure::Unreachable);
        }
        Ok(build)
    }
}

impl Provider for Codex {
    fn status<'a>(&'a self, _key: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        Box::pin(self.bridge.status(Cli::Codex))
    }

    fn answer<'a>(
        &'a self,
        request: ProviderRequest,
        _key: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        Box::pin(self.turn(request))
    }
}

/// The exec's stdin: the instructions, the schema, and the turn. An image has no slot on Codex,
/// so the document says it was withheld.
fn prompt(request: &ProviderRequest) -> String {
    let document = prompt_document(request, request.image.is_some());
    format!(
        "{}\n\nAnswer with one JSON object that matches this JSON Schema, and nothing else.\n{ANSWER_SCHEMA}\n\n{document}",
        request.instructions
    )
}

/// The tool names `codex debug prompt-input` shows, or `None` for anything it cannot read.
fn visible_tools(shown: &str) -> Option<Vec<String>> {
    let items: Value = serde_json::from_str(shown).ok()?;
    let mut names = Vec::new();
    for item in items.as_array()? {
        match item["type"].as_str() {
            Some("message") => {}
            Some("additional_tools") => tool_names(item["tools"].as_array()?, "", &mut names)?,
            _ => return None,
        }
    }
    Some(names)
}

fn tool_names(tools: &[Value], prefix: &str, names: &mut Vec<String>) -> Option<()> {
    for tool in tools {
        let name = tool["name"].as_str()?;
        match (tool["type"].as_str(), tool["tools"].as_array()) {
            (Some("namespace"), Some(inner)) => {
                tool_names(inner, &format!("{prefix}{name}."), names)?;
            }
            _ => names.push(format!("{prefix}{name}")),
        }
    }
    Some(())
}

/// What the exec's JSON events said.
#[derive(Default)]
struct Events {
    last_message: Option<String>,
    failure: Option<String>,
}

impl Events {
    /// Refuses the turn at the first item that is not a message, a thought, or a call on the gcs
    /// server.
    fn read(&mut self, line: &str) -> Result<(), ProviderFailure> {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return Ok(());
        };
        let kind = event["type"].as_str().unwrap_or("");
        match kind {
            "error" => self.failure = event["message"].as_str().map(str::to_owned),
            "turn.failed" => self.failure = event["error"]["message"].as_str().map(str::to_owned),
            _ => {}
        }
        let item = &event["item"];
        if !matches!(kind, "item.started" | "item.updated" | "item.completed") || !item.is_object()
        {
            return Ok(());
        }
        match item["type"].as_str().unwrap_or("") {
            "agent_message" => {
                if kind == "item.completed" {
                    self.last_message = Some(item["text"].as_str().unwrap_or("").to_owned());
                }
                Ok(())
            }
            "reasoning" | "error" => Ok(()),
            // The tool check showed the gcs server offers exactly this turn's tools.
            "mcp_tool_call" if item["server"] == "gcs" => Ok(()),
            other => {
                tracing::warn!(
                    item = other,
                    "codex used something outside this turn's tools"
                );
                Err(ProviderFailure::BadAnswer)
            }
        }
    }
}

/// The answer in a message, which may sit in a Markdown code fence.
fn answer_of(message: &str) -> Option<RawAnswer> {
    let body = message.trim();
    let body = body
        .strip_prefix("```json")
        .or_else(|| body.strip_prefix("```"))
        .and_then(|inner| inner.strip_suffix("```"))
        .map_or(body, str::trim);
    let document: Value = serde_json::from_str(body).ok()?;
    if !document.is_object() {
        return None;
    }
    serde_json::from_value(document).ok()
}

/// What a Codex error means. Codex puts an API error into its message as JSON. Only the class is
/// logged, never the text.
fn failure_of(text: &str) -> ProviderFailure {
    let (status, codes, message) = match serde_json::from_str::<Value>(text) {
        Ok(error) if error.is_object() => {
            let inner = &error["error"];
            let codes: Vec<String> = ["code", "type"]
                .iter()
                .filter_map(|key| inner[*key].as_str().map(str::to_owned))
                .collect();
            let message = inner["message"].as_str().unwrap_or(text).to_owned();
            (error["status"].as_i64(), codes, message)
        }
        _ => (None, Vec::new(), text.to_owned()),
    };
    let message = message.to_lowercase();
    let limit_words = [
        "rate limit",
        "rate_limit",
        "rate-limit",
        "ratelimit",
        "usage limit",
        "usage_limit",
        "usage-limit",
        "usagelimit",
        "limit reached",
        "out of credits",
        "quota",
    ];
    if status == Some(429)
        || codes
            .iter()
            .any(|code| LIMIT_CODES.contains(&code.as_str()))
        || limit_words.iter().any(|word| message.contains(word))
    {
        tracing::info!(class = "rate_limited", "codex gave no answer");
        return ProviderFailure::RateLimited;
    }
    let login = ["log in", "login", "auth", "credential", "sign in", "signin"];
    let class = if status == Some(401) || login.iter().any(|word| message.contains(word)) {
        "not_logged_in"
    } else {
        "cli_error"
    };
    tracing::info!(class, "codex gave no answer");
    ProviderFailure::Unreachable
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::provider::{INSTRUCTIONS, ImageMediaType, TurnImage};
    use crate::settings::TaskKind;

    fn image_turn() -> ProviderRequest {
        ProviderRequest {
            instructions: INSTRUCTIONS,
            task: TaskKind::Image,
            model: None,
            tools: None,
            history: Vec::new(),
            utterance: "지도에 무엇이 보여?".to_owned(),
            evidence: Vec::new(),
            image: Some(TurnImage {
                media_type: ImageMediaType::Png,
                data: "iVBORw0KGgoAAAANSUhEUg==".to_owned(),
            }),
        }
    }

    #[test]
    fn an_image_turn_on_codex_is_answered_without_it() {
        let stdin = prompt(&image_turn());
        assert!(!stdin.contains("iVBORw0KGgo"), "no image bytes reach Codex");
        let document = stdin.lines().last().unwrap();
        let document: Value = serde_json::from_str(document).unwrap();
        assert_eq!(document["image_withheld"], true);
        assert_eq!(document["utterance"], "지도에 무엇이 보여?");
        assert!(stdin.starts_with(INSTRUCTIONS));
        assert!(stdin.contains(ANSWER_SCHEMA));

        let mut text_turn = image_turn();
        text_turn.image = None;
        let stdin = prompt(&text_turn);
        let document: Value = serde_json::from_str(stdin.lines().last().unwrap()).unwrap();
        assert_eq!(document.get("image_withheld"), None);
    }

    #[test]
    fn an_answer_may_sit_in_a_code_fence() {
        let answer = json!({ "reply": "네.", "facts": [], "guesses": [], "next_checks": [] });
        for message in [
            answer.to_string(),
            format!("```json\n{answer}\n```"),
            format!("```\n{answer}\n```"),
        ] {
            assert_eq!(answer_of(&message).unwrap().reply.as_deref(), Some("네."));
        }
        assert!(answer_of("[]").is_none());
    }
}
