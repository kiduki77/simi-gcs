//! The argv, env and files of every CLI the shell runs. The server picks only slot values; each is
//! checked here, and a [`Plan`] comes only from [`plan`].

use std::path::Path;

use serde_json::json;

use super::wire::{BridgeRequest, Cli, McpRequest};

/// The server's MCP route, the one a bridged CLI may reach.
pub const MCP_PATH: &str = "/api/assistant/v1/mcp";
/// The variable that hands Codex the MCP bearer.
pub const MCP_TOKEN_ENV: &str = "GCS_ASSISTANT_MCP_TOKEN";
/// The HTTP port of the GCS the shell lets a CLI reach.
pub const GCS_PORT: u16 = 8000;

/// The most bytes a free-text slot holds.
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// The old shell's cap was 64; this GCS offers more tools than that (G7-04 amendments A2, A3).
/// The binding limit is the Windows command line, which `real_turn_fits_the_shell_rules` checks.
const MAX_TOOLS: usize = 256;

pub const MCP_CONFIG_FILE: &str = "mcp.json";
/// The instructions go by file: on the command line they would pass Windows' 32,767 limit.
pub const SYSTEM_PROMPT_FILE: &str = "system.md";
pub const CATALOG_FILE: &str = "catalog.json";
pub const PROBE_HOME_DIR: &str = "home";

const CODEX_ISOLATION_FLAGS: &[&str] = &[
    "--disable",
    "shell_tool",
    "--disable",
    "unified_exec",
    "--disable",
    "apps",
    "--disable",
    "plugins",
    "--disable",
    "multi_agent",
    "--disable",
    "computer_use",
    "--disable",
    "browser_use",
    "--disable",
    "image_generation",
    "--disable",
    "view_image",
    "--disable",
    "hooks",
    "--disable",
    "memories",
    "--disable",
    "tool_suggest",
    "--disable",
    "goals",
    "-c",
    r#"web_search="disabled""#,
    "-c",
    "tools.experimental_request_user_input.enabled=false",
    "-c",
    r#"sandbox_mode="read-only""#,
];
const CODEX_EXEC_FLAGS: &[&str] = &[
    "exec",
    "--ignore-user-config",
    "--ignore-rules",
    "--skip-git-repo-check",
    "--ephemeral",
    "--json",
];

/// What the shell accepts beyond the fixed argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allowed {
    pub gcs_port: u16,
}

/// A file written into the op's run dir before the CLI starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFile {
    pub name: &'static str,
    pub content: String,
}

/// One process op, ready to start under `run_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    cli: Cli,
    args: Vec<String>,
    env: Vec<(String, String)>,
    files: Vec<RunFile>,
    pin_catalog_for: Option<String>,
}

impl Plan {
    pub fn cli(&self) -> Cli {
        self.cli
    }

    /// The argv after the executable.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Variables set for the CLI on top of the kept ones.
    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    pub fn files(&self) -> &[RunFile] {
        &self.files
    }

    /// Codex runs with a catalog pinned to this one model.
    pub fn pin_catalog_for(&self) -> Option<&str> {
        self.pin_catalog_for.as_deref()
    }
}

fn refuse(field: &str) -> String {
    format!("invalid_argument:{field}")
}

fn valid_model(model: &str) -> bool {
    let mut chars = model.chars();
    model.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn valid_text(text: &str) -> bool {
    text.len() <= MAX_TEXT_BYTES && !text.contains('\0')
}

fn valid_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn valid_credential(credential: &str) -> bool {
    (16..=256).contains(&credential.len())
        && credential
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn valid_mcp_url(url: &str, port: u16) -> bool {
    url == format!("http://127.0.0.1:{port}{MCP_PATH}")
        || url == format!("http://[::1]:{port}{MCP_PATH}")
}

fn checked_mcp<'a>(
    mcp: Option<&'a McpRequest>,
    allowed: &Allowed,
) -> Result<Option<&'a McpRequest>, String> {
    let Some(mcp) = mcp else {
        return Ok(None);
    };
    if !valid_mcp_url(&mcp.url, allowed.gcs_port) {
        return Err(refuse("mcp.url"));
    }
    if !valid_credential(&mcp.credential) {
        return Err(refuse("mcp.credential"));
    }
    if mcp.tool_names.len() > MAX_TOOLS || !mcp.tool_names.iter().all(|name| valid_tool_name(name))
    {
        return Err(refuse("mcp.tool_names"));
    }
    Ok(Some(mcp))
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

fn claude_stream(
    model: &str,
    system: &str,
    schema: &str,
    mcp: Option<&McpRequest>,
    run_dir: &Path,
) -> Plan {
    let mut args = strings(&[
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--tools",
        "",
        "--strict-mcp-config",
    ]);
    let mut files = Vec::new();
    if let Some(mcp) = mcp {
        args.extend([
            "--mcp-config".to_owned(),
            path_text(&run_dir.join(MCP_CONFIG_FILE)),
        ]);
        // Only an http server: a stdio server would be a command.
        let config = json!({ "mcpServers": { "gcs": {
            "type": "http",
            "url": mcp.url,
            "headers": { "Authorization": format!("Bearer {}", mcp.credential) },
        } } });
        files.push(RunFile {
            name: MCP_CONFIG_FILE,
            content: config.to_string(),
        });
        if !mcp.tool_names.is_empty() {
            args.push("--allowedTools".to_owned());
            args.extend(
                mcp.tool_names
                    .iter()
                    .map(|name| format!("mcp__gcs__{name}")),
            );
        }
    }
    args.extend(strings(&[
        "--permission-prompts",
        "none",
        "--setting-sources",
        "",
        "--disable-slash-commands",
        "--no-session-persistence",
        "--system-prompt-file",
    ]));
    args.push(path_text(&run_dir.join(SYSTEM_PROMPT_FILE)));
    files.push(RunFile {
        name: SYSTEM_PROMPT_FILE,
        content: system.to_owned(),
    });
    args.extend([
        format!("--json-schema={schema}"),
        format!("--model={model}"),
    ]);
    Plan {
        cli: Cli::Claude,
        args,
        env: Vec::new(),
        files,
        pin_catalog_for: None,
    }
}

fn codex_session_flags(model: &str, mcp: Option<&McpRequest>, run_dir: &Path) -> Vec<String> {
    let catalog = serde_json::Value::String(path_text(&run_dir.join(CATALOG_FILE))).to_string();
    let mut flags = strings(CODEX_ISOLATION_FLAGS);
    flags.extend([
        "-c".to_owned(),
        format!("model=\"{model}\""),
        "-c".to_owned(),
        format!("model_catalog_json={catalog}"),
    ]);
    if let Some(mcp) = mcp {
        flags.extend([
            "-c".to_owned(),
            format!("mcp_servers.gcs.url=\"{}\"", mcp.url),
            "-c".to_owned(),
            format!("mcp_servers.gcs.bearer_token_env_var=\"{MCP_TOKEN_ENV}\""),
            "-c".to_owned(),
            r#"mcp_servers.gcs.default_tools_approval_mode="approve""#.to_owned(),
        ]);
    }
    flags
}

/// Refused with the wire reason, such as `invalid_argument:model`.
pub fn plan(request: &BridgeRequest, allowed: &Allowed, run_dir: &Path) -> Result<Plan, String> {
    match request {
        BridgeRequest::ClaudeStream {
            model,
            system,
            schema,
            mcp,
        } => {
            if !valid_model(model) {
                return Err(refuse("model"));
            }
            if !valid_text(system) {
                return Err(refuse("system"));
            }
            let is_object = serde_json::from_str::<serde_json::Value>(schema)
                .is_ok_and(|schema| schema.is_object());
            if schema.len() > MAX_TEXT_BYTES || !is_object {
                return Err(refuse("schema"));
            }
            let mcp = checked_mcp(mcp.as_ref(), allowed)?;
            Ok(claude_stream(model, system, schema, mcp, run_dir))
        }
        BridgeRequest::CodexExec { model, mcp } | BridgeRequest::CodexProbe { model, mcp } => {
            if !valid_model(model) {
                return Err(refuse("model"));
            }
            let mcp = checked_mcp(mcp.as_ref(), allowed)?;
            let mut env: Vec<(String, String)> = mcp
                .map(|mcp| (MCP_TOKEN_ENV.to_owned(), mcp.credential.clone()))
                .into_iter()
                .collect();
            let args = if matches!(request, BridgeRequest::CodexExec { .. }) {
                let mut args = strings(CODEX_EXEC_FLAGS);
                args.extend(codex_session_flags(model, mcp, run_dir));
                args.push("-".to_owned());
                args
            } else {
                // `prompt-input` has no --ignore-user-config, so an empty CODEX_HOME drops it.
                env.push((
                    "CODEX_HOME".to_owned(),
                    path_text(&run_dir.join(PROBE_HOME_DIR)),
                ));
                let mut args = strings(&["debug", "prompt-input"]);
                args.extend(codex_session_flags(model, mcp, run_dir));
                args
            };
            Ok(Plan {
                cli: Cli::Codex,
                args,
                env,
                files: Vec::new(),
                pin_catalog_for: Some(model.clone()),
            })
        }
        BridgeRequest::Status { .. }
        | BridgeRequest::Login { .. }
        | BridgeRequest::Logout { .. } => Err("unknown_request".to_owned()),
    }
}

/// Commands whose argv takes no slot at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixedCommand {
    Version,
    CodexDebugModels,
    Status(Cli),
    Login(Cli),
    Logout(Cli),
}

/// The argv after the executable.
pub fn fixed_args(command: FixedCommand) -> &'static [&'static str] {
    match command {
        FixedCommand::Version => &["--version"],
        FixedCommand::CodexDebugModels => &["debug", "models"],
        FixedCommand::Status(Cli::Claude) => &["auth", "status", "--json"],
        FixedCommand::Status(Cli::Codex) => &["login", "status"],
        FixedCommand::Login(Cli::Claude) => &["auth", "login", "--claudeai"],
        FixedCommand::Login(Cli::Codex) => &["login"],
        FixedCommand::Logout(Cli::Claude) => &["auth", "logout"],
        FixedCommand::Logout(Cli::Codex) => &["logout"],
    }
}
