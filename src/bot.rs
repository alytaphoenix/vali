//! Durable bot configurations and their validation rules.
//!
//! Types here mirror plan §2 verbatim. Configurations are stored as TOML in
//! `bots/<slug>/bot.toml` and never contain expanded secret values.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, Local};
use regex::Regex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

fn default_version() -> u32 {
    1
}

/// A persisted bot workspace configuration (`bots/<slug>/bot.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BotConfig {
    /// Schema version, currently always `1`.
    #[serde(default = "default_version")]
    pub version: u32,
    /// Stable bot identity.
    pub id: Uuid,
    /// Human-readable name (unique case-insensitively across bots).
    pub name: String,
    /// Directory-safe identifier under `bots/`.
    pub slug: String,
    /// Directory the bot operates in.
    pub workspace: PathBuf,
    /// Runtime selection and settings.
    pub runtime: RuntimeConfig,
    /// Scheduled automations owned by this bot.
    #[serde(default)]
    pub automations: Vec<Automation>,
    /// Whether all schedules for this bot are paused.
    #[serde(default)]
    pub schedules_paused: bool,
    /// Inbound and outbound webhook settings.
    pub webhooks: WebhookConfig,
}

/// Runtime selection and per-runtime settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeConfig {
    /// Which runtime family this bot uses.
    pub kind: RuntimeKind,
    /// Optional model override.
    pub model: Option<String>,
    /// Permission posture requested for runs.
    pub permission: PermissionMode,
    /// Required when `kind` is `Custom`.
    pub custom: Option<CustomCommand>,
    /// Required when `kind` is `Forseti`.
    pub forseti: Option<ForsetiConfig>,
    /// Generic MCP servers attached to the bot.
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
}

impl RuntimeConfig {
    /// Construct a runtime config with no optional sub-configs.
    pub fn new(kind: RuntimeKind, permission: PermissionMode) -> Self {
        Self {
            kind,
            model: None,
            permission,
            custom: None,
            forseti: None,
            mcp_servers: Vec::new(),
        }
    }
}

/// Supported runtime families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    Pi,
    OpenCode,
    Omp,
    Vibe,
    Custom,
    Forseti,
    Acp,
}

impl RuntimeKind {
    /// Stable short label for display and run records.
    pub fn label(self) -> &'static str {
        match self {
            RuntimeKind::Pi => "pi",
            RuntimeKind::OpenCode => "opencode",
            RuntimeKind::Omp => "omp",
            RuntimeKind::Vibe => "vibe",
            RuntimeKind::Custom => "custom",
            RuntimeKind::Forseti => "forseti",
            RuntimeKind::Acp => "acp",
        }
    }
}

/// Permission posture for a bot run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    ReadOnly,
    Edit,
    FullAccess,
}

impl PermissionMode {
    /// Stable label.
    pub fn label(self) -> &'static str {
        match self {
            PermissionMode::ReadOnly => "read_only",
            PermissionMode::Edit => "edit",
            PermissionMode::FullAccess => "full_access",
        }
    }
}

/// Embedded Forseti workflow configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForsetiConfig {
    /// Workflow definition (`*.forseti.json`), relative to the bot dir or absolute.
    pub workflow: PathBuf,
    /// How agents in the workflow are driven.
    pub driver: DriverKind,
    /// Database override; defaults to `settings.forseti_database`.
    pub database: Option<PathBuf>,
    /// Embedded provider settings when `driver` is `Embedded`.
    pub embedded: Option<EmbeddedProvider>,
}

/// Agent driver for a Forseti workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    Embedded,
    Pi,
    OpenCode,
    Omp,
    Vibe,
    Custom,
}

impl DriverKind {
    /// Map to the `RuntimeKind` used when driving external agents.
    pub fn runtime_kind(self) -> Option<RuntimeKind> {
        match self {
            DriverKind::Embedded => None,
            DriverKind::Pi => Some(RuntimeKind::Pi),
            DriverKind::OpenCode => Some(RuntimeKind::OpenCode),
            DriverKind::Omp => Some(RuntimeKind::Omp),
            DriverKind::Vibe => Some(RuntimeKind::Vibe),
            DriverKind::Custom => Some(RuntimeKind::Custom),
        }
    }
}

/// Provider configuration for the embedded Forseti driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddedProvider {
    pub base_url: String,
    pub api_key_env: String,
    pub efficient_model: String,
    pub capable_model: String,
}

impl Default for EmbeddedProvider {
    fn default() -> Self {
        let agent = forseti::model::AgentDefinition::default();
        Self {
            base_url: agent.base_url,
            api_key_env: agent.api_key_env,
            efficient_model: agent.efficient_model,
            capable_model: agent.capable_model,
        }
    }
}

/// User-defined command runtime settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomCommand {
    pub program: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
}

/// A scheduled prompt automation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Automation {
    pub id: Uuid,
    pub name: String,
    pub prompt: String,
    pub cron: String,
    pub enabled: bool,
    pub next_run_at: DateTime<Local>,
    pub last_run_at: Option<DateTime<Local>>,
}

/// Inbound and outbound webhook configuration for one bot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct WebhookConfig {
    pub inbound_enabled: bool,
    /// Base64url-encoded SHA-256 digest of the bearer token.
    pub bearer_sha256: Option<String>,
    #[serde(default)]
    pub outbound: Vec<OutboundWebhook>,
}

impl WebhookConfig {
    /// Enable or disable inbound delivery. Disabling clears the bearer digest.
    pub fn set_inbound_enabled(&mut self, enabled: bool) {
        self.inbound_enabled = enabled;
        if !enabled {
            self.bearer_sha256 = None;
        }
    }
}

/// A named outbound webhook destination.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboundWebhook {
    pub name: String,
    pub url: String,
    pub method: OutboundMethod,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub enabled: bool,
}

/// Allowed outbound HTTP methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundMethod {
    Post,
    Put,
    Patch,
}

impl OutboundMethod {
    /// Uppercase HTTP method name.
    pub fn as_http(self) -> &'static str {
        match self {
            OutboundMethod::Post => "POST",
            OutboundMethod::Put => "PUT",
            OutboundMethod::Patch => "PATCH",
        }
    }
}

/// An MCP server attached to a bot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
#[allow(non_camel_case_types)]
pub enum McpServer {
    stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        cwd: Option<PathBuf>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    http {
        name: String,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

impl McpServer {
    /// Server name.
    pub fn name(&self) -> &str {
        match self {
            McpServer::stdio { name, .. } | McpServer::http { name, .. } => name,
        }
    }

    /// Validate `${NAME}` references in env/header values.
    fn validate_refs(&self) -> Result<(), BotError> {
        match self {
            McpServer::stdio { env, .. } => {
                for (key, value) in env {
                    find_env_refs(value)
                        .map_err(|e| BotError::Invalid(format!("env {key}: {e}")))?;
                }
                Ok(())
            }
            McpServer::http { headers, url, .. } => {
                for (key, value) in headers {
                    find_env_refs(value)
                        .map_err(|e| BotError::Invalid(format!("header {key}: {e}")))?;
                }
                find_env_refs(url).map_err(|e| BotError::Invalid(format!("url: {e}")))?;
                Ok(())
            }
        }
    }
}

static SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,48}$").unwrap());
static NAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").unwrap());
static ENV_REF_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([^}]*)\}").unwrap());

/// Reserved MCP server names used by Vali's own integrations.
pub const RESERVED_MCP_NAMES: [&str; 2] = ["forseti", "vali"];

impl BotConfig {
    /// Validate everything checkable from a single config in isolation.
    pub fn validate(&self) -> Result<(), BotError> {
        if self.version != 1 {
            return Err(BotError::Invalid(format!(
                "unsupported bot config version {}",
                self.version
            )));
        }
        if self.name.trim().is_empty() {
            return Err(BotError::Invalid("bot name must not be empty".into()));
        }
        if !SLUG_RE.is_match(&self.slug) {
            return Err(BotError::Invalid(format!(
                "slug '{}' must match ^[a-z0-9][a-z0-9-]{{0,48}}$",
                self.slug
            )));
        }
        if !self.workspace.is_dir() {
            return Err(BotError::Invalid(format!(
                "workspace directory does not exist: {}",
                self.workspace.display()
            )));
        }

        match self.runtime.kind {
            RuntimeKind::Custom => {
                let custom = self.runtime.custom.as_ref().ok_or_else(|| {
                    BotError::Invalid("custom runtime requires custom command".into())
                })?;
                if custom.program.as_os_str().is_empty() {
                    return Err(BotError::Invalid("custom program must not be empty".into()));
                }
            }
            RuntimeKind::Forseti => {
                let forseti = self.runtime.forseti.as_ref().ok_or_else(|| {
                    BotError::Invalid("forseti runtime requires forseti config".into())
                })?;
                validate_managed_path(&forseti.workflow)?;
            }
            RuntimeKind::Acp => {
                let custom = self.runtime.custom.as_ref().ok_or_else(|| {
                    BotError::Invalid("ACP runtime requires a command (program and args)".into())
                })?;
                if custom.program.as_os_str().is_empty() {
                    return Err(BotError::Invalid("ACP program must not be empty".into()));
                }
            }
            _ => {}
        }

        // MCP server names: pattern, uniqueness, reserved names, env refs.
        let mut mcp_names = BTreeSet::new();
        for server in &self.runtime.mcp_servers {
            validate_named_item(server.name(), &mut mcp_names, "MCP")?;
            if RESERVED_MCP_NAMES
                .iter()
                .any(|reserved| server.name().eq_ignore_ascii_case(reserved))
            {
                return Err(BotError::Invalid(format!(
                    "MCP server name '{}' is reserved",
                    server.name()
                )));
            }
            server.validate_refs()?;
        }

        // Outbound webhooks: names, URLs, and header env refs.
        let mut outbound_names = BTreeSet::new();
        for hook in &self.webhooks.outbound {
            validate_named_item(&hook.name, &mut outbound_names, "outbound")?;
            validate_http_url(&hook.url)?;
            for (key, value) in &hook.headers {
                find_env_refs(value)
                    .map_err(|e| BotError::Invalid(format!("header {key}: {e}")))?;
            }
        }

        // Inbound bearer digest rules.
        match (self.webhooks.inbound_enabled, &self.webhooks.bearer_sha256) {
            (true, Some(digest)) if !digest.is_empty() => {}
            (true, _) => {
                return Err(BotError::Invalid(
                    "inbound webhooks require a bearer_sha256 digest".into(),
                ));
            }
            (false, Some(_)) => {
                return Err(BotError::Invalid(
                    "disabled inbound webhooks must not retain a bearer digest".into(),
                ));
            }
            (false, None) => {}
        }

        // Automation cron expressions are validated by the scheduler.
        for automation in &self.automations {
            crate::scheduler::parse_cron(&automation.cron).map_err(|e| {
                BotError::Invalid(format!("automation '{}' cron: {e}", automation.name))
            })?;
        }

        Ok(())
    }

    /// Normalize invariants that mutate state (e.g. clearing disabled digests).
    pub fn normalize(&mut self) {
        self.webhooks
            .set_inbound_enabled(self.webhooks.inbound_enabled);
    }

    /// Preflight validation of `${NAME}` references against the inherited environment.
    pub fn preflight_env(&self) -> Result<(), BotError> {
        for server in &self.runtime.mcp_servers {
            match server {
                McpServer::stdio { env, .. } => {
                    for (key, value) in env {
                        expand_env_refs(value)
                            .map_err(|e| BotError::Invalid(format!("env {key}: {e}")))?;
                    }
                }
                McpServer::http { headers, .. } => {
                    for (key, value) in headers {
                        expand_env_refs(value)
                            .map_err(|e| BotError::Invalid(format!("header {key}: {e}")))?;
                    }
                }
            }
        }
        for hook in &self.webhooks.outbound {
            expand_env_refs(&hook.url)
                .map_err(|e| BotError::Invalid(format!("outbound '{}' url: {e}", hook.name)))?;
            for (key, value) in &hook.headers {
                expand_env_refs(value)
                    .map_err(|e| BotError::Invalid(format!("header {key}: {e}")))?;
            }
        }
        Ok(())
    }
}

fn validate_named_item(
    name: &str,
    seen: &mut BTreeSet<String>,
    kind: &str,
) -> Result<(), BotError> {
    if !NAME_RE.is_match(name) {
        return Err(BotError::Invalid(format!(
            "{kind} name '{name}' must match ^[A-Za-z0-9_-]{{1,64}}$"
        )));
    }
    if !seen.insert(name.to_string()) {
        return Err(BotError::Invalid(format!("duplicate {kind} name '{name}'")));
    }
    Ok(())
}

fn validate_http_url(url: &str) -> Result<(), BotError> {
    if url.contains("${") {
        find_env_refs(url).map_err(|e| BotError::Invalid(format!("url: {e}")))?;
        return Ok(());
    }
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| {
            BotError::Invalid(format!("outbound URL must be absolute HTTP(S): '{url}'"))
        })?;
    if rest.is_empty() || rest.starts_with('/') || rest.contains(char::is_whitespace) {
        return Err(BotError::Invalid(format!(
            "outbound URL is invalid: '{url}'"
        )));
    }
    Ok(())
}

/// Managed paths must not contain `..` components.
pub fn validate_managed_path(path: &Path) -> Result<(), BotError> {
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(BotError::Invalid(format!(
                "managed path must not contain '..': {}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Extract `${NAME}` variable names from a string, rejecting malformed references.
pub fn find_env_refs(value: &str) -> Result<Vec<String>, BotError> {
    let mut names = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(BotError::Invalid(format!(
                "unclosed '${{' reference in '{value}'"
            )));
        };
        let name = &after[..end];
        if !valid_env_name(name) {
            return Err(BotError::Invalid(format!(
                "invalid environment variable reference '${{{name}}}'"
            )));
        }
        names.push(name.to_string());
        rest = &after[end + 1..];
    }
    // Any remaining `${` would have been caught above; also reject stray `}`-less braces.
    Ok(names)
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Expand `${NAME}` references from Vali's inherited environment.
pub fn expand_env_refs(value: &str) -> Result<String, BotError> {
    let mut out = String::with_capacity(value.len());
    let mut last = 0;
    for cap in ENV_REF_RE.captures_iter(value) {
        let whole = cap.get(0).unwrap();
        let name = cap.get(1).unwrap().as_str();
        if !valid_env_name(name) {
            return Err(BotError::Invalid(format!("invalid variable '${{{name}}}'")));
        }
        let resolved = std::env::var(name)
            .map_err(|_| BotError::Invalid(format!("environment variable '{name}' is not set")))?;
        out.push_str(&value[last..whole.start()]);
        out.push_str(&resolved);
        last = whole.end();
    }
    out.push_str(&value[last..]);
    Ok(out)
}

/// Errors raised when validating a bot config.
#[derive(Debug, thiserror::Error)]
pub enum BotError {
    #[error("{0}")]
    Invalid(String),
}
