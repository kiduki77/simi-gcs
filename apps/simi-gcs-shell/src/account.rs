//! The operator's CLI: installed or not, logged in or not, and logging in and out. A login runs
//! in the operator's session, so it opens the operator's browser. A status carries only the
//! fields the server reads, with the email masked.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use cli_sandbox::bridge::{Cli, FixedCommand, Launch, Spawned};
use serde_json::{Value, json};

use crate::runner::{RunContext, run_short};

/// How long `--version` and the login status may take each.
const STATUS_TIMEOUT: Duration = Duration::from_secs(30);
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(30);

/// `claude --version` prints "2.1.326 (Claude Code)"; `codex --version` prints
/// "codex-cli 0.167.0".
pub fn version_of(cli: Cli, stdout: &str, code: Option<i32>) -> Option<String> {
    let mut words = stdout.split_whitespace();
    match cli {
        Cli::Claude => words.next(),
        Cli::Codex if code == Some(0) => words.last(),
        Cli::Codex => None,
    }
    .map(str::to_owned)
}

fn mask_email(email: &str) -> String {
    match email.split_once('@') {
        Some((name, domain)) => format!("{}***@{domain}", name.chars().take(2).collect::<String>()),
        None => email.to_owned(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Login {
    pub logged_in: bool,
    pub auth_method: Option<String>,
    pub subscription: Option<String>,
    pub account: Option<String>,
}

/// What `claude auth status --json` says. Anything unreadable is logged out.
pub fn parse_claude_auth_status(stdout: &str) -> Login {
    let status: Value = serde_json::from_str(stdout).unwrap_or(Value::Null);
    let text = |key: &str| status.get(key).and_then(Value::as_str).map(str::to_owned);
    Login {
        logged_in: status.get("loggedIn") == Some(&Value::Bool(true)),
        auth_method: text("authMethod"),
        subscription: text("subscriptionType"),
        account: text("email").map(|email| mask_email(&email)),
    }
}

fn status_data(installed: Option<&Path>, version: Option<&str>, login: &Login) -> Value {
    json!({
        "installed": installed.is_some(),
        "path": installed.map(|path| path.to_string_lossy().into_owned()),
        "version": version,
        "logged_in": login.logged_in,
        "auth_method": login.auth_method,
        "subscription": login.subscription,
        "account": login.account,
    })
}

/// The `status` result of `cli`.
pub async fn status(cli: Cli, context: &RunContext) -> Value {
    let Some(exe) = context.locate(cli) else {
        return status_data(None, None, &Login::default());
    };
    let version = match run_short(context, &exe, FixedCommand::Version, None, STATUS_TIMEOUT).await
    {
        Ok(short) => version_of(cli, &short.stdout, short.code),
        Err(_) => return status_data(Some(&exe), None, &Login::default()),
    };
    let login = match run_short(
        context,
        &exe,
        FixedCommand::Status(cli),
        None,
        STATUS_TIMEOUT,
    )
    .await
    {
        Ok(short) => match cli {
            Cli::Claude => parse_claude_auth_status(&short.stdout),
            Cli::Codex => Login {
                logged_in: short.code == Some(0),
                ..Login::default()
            },
        },
        Err(_) => Login::default(),
    };
    status_data(Some(&exe), version.as_deref(), &login)
}

/// Why a login or logout did not run, as its refusal reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountError {
    NotInstalled,
    AlreadyRunning,
    Failed,
}

impl AccountError {
    pub fn reason(self) -> &'static str {
        match self {
            AccountError::NotInstalled => "not_installed",
            AccountError::AlreadyRunning => "already_running",
            AccountError::Failed => "cli_error",
        }
    }
}

pub async fn logout(cli: Cli, context: &RunContext) -> Result<(), AccountError> {
    let exe = context.locate(cli).ok_or(AccountError::NotInstalled)?;
    run_short(
        context,
        &exe,
        FixedCommand::Logout(cli),
        None,
        LOGOUT_TIMEOUT,
    )
    .await
    .map(drop)
    .map_err(|_| AccountError::Failed)
}

/// One login process per CLI, for the whole shell. Its Job ends it when the shell ends.
static LOGINS: LazyLock<Mutex<HashMap<Cli, Spawned>>> = LazyLock::new(Mutex::default);

/// Starts `cli`'s login in the operator's session. It runs on after this returns.
pub fn start_login(cli: Cli, context: &RunContext) -> Result<(), AccountError> {
    let exe = context.locate(cli).ok_or(AccountError::NotInstalled)?;
    let mut logins = LOGINS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(login) = logins.get_mut(&cli)
        && matches!(login.child.try_wait(), Ok(None))
    {
        return Err(AccountError::AlreadyRunning);
    }
    let mut login = context
        .spawn(&exe, Launch::Fixed(FixedCommand::Login(cli)), None)
        .map_err(|_| AccountError::Failed)?;
    drop(login.child.stdin.take());
    // A full pipe nobody reads would stop the login.
    if let Some(mut pipe) = login.child.stdout.take() {
        tokio::spawn(async move { tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await });
    }
    if let Some(mut pipe) = login.child.stderr.take() {
        tokio::spawn(async move { tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await });
    }
    logins.insert(cli, login);
    Ok(())
}

#[cfg(test)]
mod tests {
    use cli_sandbox::bridge::test_vectors;

    use super::*;

    #[test]
    fn the_login_status_reads_as_the_server_expects_and_hides_the_email() {
        for case in test_vectors()["claude_auth_status"].as_array().unwrap() {
            let login = parse_claude_auth_status(case["stdout"].as_str().unwrap());
            let expect = &case["expect"];
            assert_eq!(
                login,
                Login {
                    logged_in: expect["logged_in"].as_bool().unwrap(),
                    auth_method: expect["auth_method"].as_str().map(str::to_owned),
                    subscription: expect["subscription"].as_str().map(str::to_owned),
                    account: expect["account"].as_str().map(str::to_owned),
                },
                "{case}"
            );
        }
    }

    #[test]
    fn versions_read_as_the_server_expects() {
        for case in test_vectors()["versions"].as_array().unwrap() {
            let cli: Cli = serde_json::from_value(case["cli"].clone()).unwrap();
            let code = case["code"]
                .as_i64()
                .map(|code| i32::try_from(code).unwrap());
            assert_eq!(
                version_of(cli, case["stdout"].as_str().unwrap(), code).as_deref(),
                case["expect"].as_str(),
                "{case}"
            );
        }
    }

    #[test]
    fn a_status_result_has_exactly_the_fields_the_server_accepts() {
        let keys = |value: &Value| {
            let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        let valid = &test_vectors()["status_results"]["valid"];
        let installed = status_data(
            Some(Path::new("claude.exe")),
            Some("2.1.326"),
            &Login::default(),
        );
        assert_eq!(keys(&installed), keys(&valid[0]));
        assert_eq!(
            status_data(None, None, &Login::default()),
            valid[1],
            "not installed"
        );
    }
}
