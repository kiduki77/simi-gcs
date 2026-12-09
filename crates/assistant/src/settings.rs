//! Which providers are on and which provider and model each kind of task goes to. Stored in the
//! `assistant_providers` and `assistant_routes` tables.

use serde::{Deserialize, Serialize};
use simi_store::rusqlite::{self, Connection, Transaction, params};
use utoipa::ToSchema;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    ClaudeCode,
    Codex,
}

impl ProviderId {
    pub const ALL: [ProviderId; 2] = [ProviderId::ClaudeCode, ProviderId::Codex];

    pub fn as_str(self) -> &'static str {
        match self {
            ProviderId::ClaudeCode => "claude_code",
            ProviderId::Codex => "codex",
        }
    }

    pub fn parse(text: &str) -> Option<ProviderId> {
        ProviderId::ALL.into_iter().find(|id| id.as_str() == text)
    }

    /// Where its API key lives in `gcs-secrets.json`.
    pub(crate) fn secret_key(self) -> String {
        format!("secret://assistant/{}", self.as_str())
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// Look up a value.
    Lookup,
    /// Explain why something happened or failed.
    Explain,
    /// Summarize or analyze a flight or a period.
    Summary,
    /// Read a map or camera image.
    Image,
}

impl TaskKind {
    pub const ALL: [TaskKind; 4] = [
        TaskKind::Lookup,
        TaskKind::Explain,
        TaskKind::Summary,
        TaskKind::Image,
    ];

    fn as_str(self) -> &'static str {
        match self {
            TaskKind::Lookup => "lookup",
            TaskKind::Explain => "explain",
            TaskKind::Summary => "summary",
            TaskKind::Image => "image",
        }
    }
}

const MAX_MODEL_CHARS: usize = 100;

/// A model name as its provider spells it. It reaches a command line, so only ASCII letters,
/// digits, and `.`, `_`, `-`, `:`, `/` are allowed, and it never starts with `-`, so it cannot
/// pass for a flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(try_from = "String", into = "String")]
#[schema(value_type = String)]
pub struct ModelName(String);

impl ModelName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ModelName {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let allowed =
            |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/');
        if text.is_empty()
            || text.starts_with('-')
            || text.chars().count() > MAX_MODEL_CHARS
            || !text.chars().all(allowed)
        {
            return Err("a model name is 1 to 100 of A-Z a-z 0-9 . _ - : /");
        }
        Ok(ModelName(text))
    }
}

impl From<ModelName> for String {
    fn from(name: ModelName) -> String {
        name.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskRoute {
    pub provider: ProviderId,
    /// Absent: the provider's own default model.
    pub model: Option<ModelName>,
    /// The task may call the assistant's read tools.
    pub tools: bool,
}

impl TaskRoute {
    fn default_route() -> TaskRoute {
        TaskRoute {
            provider: ProviderId::ClaudeCode,
            model: None,
            tools: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskRoutes {
    pub lookup: TaskRoute,
    pub explain: TaskRoute,
    pub summary: TaskRoute,
    pub image: TaskRoute,
}

impl TaskRoutes {
    pub fn get(&self, task: TaskKind) -> &TaskRoute {
        match task {
            TaskKind::Lookup => &self.lookup,
            TaskKind::Explain => &self.explain,
            TaskKind::Summary => &self.summary,
            TaskKind::Image => &self.image,
        }
    }

    fn get_mut(&mut self, task: TaskKind) -> &mut TaskRoute {
        match task {
            TaskKind::Lookup => &mut self.lookup,
            TaskKind::Explain => &mut self.explain,
            TaskKind::Summary => &mut self.summary,
            TaskKind::Image => &mut self.image,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EnabledProviders {
    pub claude_code: bool,
    pub codex: bool,
}

impl EnabledProviders {
    pub fn get(self, provider: ProviderId) -> bool {
        match provider {
            ProviderId::ClaudeCode => self.claude_code,
            ProviderId::Codex => self.codex,
        }
    }

    fn set(&mut self, provider: ProviderId, on: bool) {
        match provider {
            ProviderId::ClaudeCode => self.claude_code = on,
            ProviderId::Codex => self.codex = on,
        }
    }
}

/// The whole of the assistant's settings. A write replaces all of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AssistantSettings {
    pub enabled: EnabledProviders,
    pub routes: TaskRoutes,
}

impl Default for AssistantSettings {
    /// Every provider off until an admin turns one on.
    fn default() -> AssistantSettings {
        AssistantSettings {
            enabled: EnabledProviders {
                claude_code: false,
                codex: false,
            },
            routes: TaskRoutes {
                lookup: TaskRoute::default_route(),
                explain: TaskRoute::default_route(),
                summary: TaskRoute::default_route(),
                image: TaskRoute::default_route(),
            },
        }
    }
}

fn bad_column(at: usize, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        at,
        rusqlite::types::Type::Text,
        format!("unexpected value {value:?}").into(),
    )
}

fn provider_column(at: usize, text: &str) -> rusqlite::Result<ProviderId> {
    ProviderId::parse(text).ok_or_else(|| bad_column(at, text))
}

pub(crate) fn load(conn: &Connection) -> rusqlite::Result<AssistantSettings> {
    let mut settings = AssistantSettings::default();
    let mut statement = conn.prepare("SELECT provider, enabled FROM assistant_providers")?;
    let rows = statement.query_map([], |row| {
        let provider: String = row.get(0)?;
        Ok((provider_column(0, &provider)?, row.get::<_, bool>(1)?))
    })?;
    for row in rows {
        let (provider, on) = row?;
        settings.enabled.set(provider, on);
    }
    let mut statement =
        conn.prepare("SELECT task, provider, model, tools FROM assistant_routes")?;
    let rows = statement.query_map([], |row| {
        let task: String = row.get(0)?;
        let task = TaskKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == task)
            .ok_or_else(|| bad_column(0, &task))?;
        let provider: String = row.get(1)?;
        let model = row
            .get::<_, Option<String>>(2)?
            .map(|text| ModelName::try_from(text.clone()).map_err(|_| bad_column(2, &text)))
            .transpose()?;
        Ok((
            task,
            TaskRoute {
                provider: provider_column(1, &provider)?,
                model,
                tools: row.get(3)?,
            },
        ))
    })?;
    for row in rows {
        let (task, route) = row?;
        *settings.routes.get_mut(task) = route;
    }
    Ok(settings)
}

pub(crate) fn save(tx: &Transaction<'_>, settings: &AssistantSettings) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM assistant_providers", [])?;
    tx.execute("DELETE FROM assistant_routes", [])?;
    for provider in ProviderId::ALL {
        tx.execute(
            "INSERT INTO assistant_providers (provider, enabled) VALUES (?1, ?2)",
            params![provider.as_str(), settings.enabled.get(provider)],
        )?;
    }
    for task in TaskKind::ALL {
        let route = settings.routes.get(task);
        tx.execute(
            "INSERT INTO assistant_routes (task, provider, model, tools) VALUES (?1, ?2, ?3, ?4)",
            params![
                task.as_str(),
                route.provider.as_str(),
                route.model.as_ref().map(ModelName::as_str),
                route.tools
            ],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_names_that_could_break_a_command_line_are_refused() {
        for bad in ["", "a b", "x;rm", "--flag", &"m".repeat(101)] {
            assert!(ModelName::try_from(bad.to_owned()).is_err(), "{bad:?}");
        }
        assert!(ModelName::try_from("claude-sonnet-5-5".to_owned()).is_ok());
        assert!(ModelName::try_from("openai/gpt-5.1:high".to_owned()).is_ok());
    }
}
