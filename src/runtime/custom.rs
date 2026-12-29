//! Custom user-defined CLI command adapter.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::bot::{BotConfig, CustomCommand, RuntimeKind};
use crate::runtime::process::{
    MAX_ANSWER_BYTES, Normalizer, Parser, ProcessSpec, find_executable, run_process,
};
use crate::runtime::{AgentRuntime, RunRequest, RuntimeContext, RuntimeEvent, RuntimeEventKind};

/// Token types accepted in custom command output for structured normalization.
pub const KNOWN_JSON_TYPES: [&str; 27] = [
    "session",
    "agent_start",
    "agent_end",
    "agent_settled",
    "turn_start",
    "turn_end",
    "message_start",
    "message_update",
    "message_end",
    "tool_execution_start",
    "tool_execution_update",
    "tool_execution_end",
    "notice",
    "text",
    "tool_use",
    "step_start",
    "step_finish",
    "error",
    "message",
    "effect",
    "reasoning",
    "callback",
    "checkpoint",
    // allow a couple of common synonyms while keeping the check explicit
    "session_update",
    "run_started",
    "run_finished",
    "result",
];

/// Custom command adapter. Permissions are advisory and unenforced.
pub struct CustomRuntime {
    pub context: RuntimeContext,
    pub bot_dir: Option<PathBuf>,
}

impl CustomRuntime {
    pub fn new(context: RuntimeContext) -> Self {
        Self {
            context,
            bot_dir: None,
        }
    }
}

#[async_trait]
impl AgentRuntime for CustomRuntime {
    async fn validate(&self, bot: &BotConfig) -> anyhow::Result<()> {
        if bot.runtime.kind != RuntimeKind::Custom {
            anyhow::bail!(
                "CustomRuntime cannot run runtime kind {:?}",
                bot.runtime.kind
            );
        }
        bot.validate()?;
        bot.preflight_env()?;
        let custom = bot
            .runtime
            .custom
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("custom command missing"))?;
        if find_executable(&custom.program.to_string_lossy()).is_none() {
            anyhow::bail!(
                "missing executable '{}' for custom bot",
                custom.program.display()
            );
        }
        Ok(())
    }

    async fn execute(
        &self,
        request: RunRequest,
        events: mpsc::Sender<RuntimeEvent>,
        cancel: watch::Receiver<bool>,
    ) -> anyhow::Result<crate::runtime::RunOutcome> {
        let custom: CustomCommand = request
            .bot
            .runtime
            .custom
            .clone()
            .ok_or_else(|| anyhow::anyhow!("custom command missing"))?;
        let run_dir = request.run_dir.clone();
        std::fs::create_dir_all(&run_dir)?;
        let system_path = run_dir.join("system.md");
        let system_text = if let Ok(text) = std::fs::read_to_string(&system_path) {
            text
        } else {
            crate::runtime::pi::default_system_text(&request)
        };
        // Label custom permission mode as advisory/unenforced.
        let labeled_system = format!(
            "{}\n\n[Vali note: permission mode '{}' for custom commands is advisory/unenforced.]\n",
            system_text.trim_end(),
            request.bot.runtime.permission.label()
        );
        crate::runtime::process::write_system_file(&run_dir, &labeled_system)?;

        let bot_dir = self
            .bot_dir
            .clone()
            .or_else(|| find_bot_dir(&run_dir))
            .unwrap_or_else(|| request.bot.workspace.clone());

        // Stable session id: resume id if given, otherwise derive from session_key.
        let session_id = request.resume_id.clone().unwrap_or_else(|| {
            Uuid::new_v5(
                &Uuid::NAMESPACE_OID,
                format!("vali-custom:{}", request.session_key).as_bytes(),
            )
            .to_string()
        });

        // `{prompt}` expands to a run-scoped prompt file path so multi-line prompts
        // never hit argv limits and tools like `/bin/cat {prompt}` read it directly.
        let prompt_file = run_dir.join("prompt.md");
        crate::atomic::write_atomic(&prompt_file, request.prompt.as_bytes())?;
        let prompt_file_str = prompt_file.to_string_lossy().into_owned();
        let has_prompt_token = custom.args.iter().any(|a| a == "{prompt}");
        let mut args = Vec::with_capacity(custom.args.len());
        for token in &custom.args {
            args.push(substitute_token(
                token,
                &prompt_file_str,
                &run_dir.join("system.md").to_string_lossy(),
                &request.bot.workspace.to_string_lossy(),
                &bot_dir.to_string_lossy(),
                &run_dir.to_string_lossy(),
                &session_id,
                request.bot.runtime.permission.label(),
                &self.context.mcp_program.to_string_lossy(),
            ));
        }

        // Outbound webhook env for custom commands (Edit/FullAccess with destinations).
        let mut env = BTreeMap::new();
        if request.bot.runtime.permission != crate::bot::PermissionMode::ReadOnly
            && crate::runtime::process::has_enabled_outbound(&request.bot)
        {
            env.insert("VALI_BOT_ID".into(), request.bot.id.to_string());
            env.insert("VALI_RUN_ID".into(), request.run_id.to_string());
            env.insert(
                "VALI_EXECUTABLE".into(),
                self.context.mcp_program.to_string_lossy().into_owned(),
            );
        }

        let mut spec = ProcessSpec::new(&custom.program, &request.bot.workspace, Parser::Custom);
        spec.args = args;
        spec.env = env;
        spec.timeout = std::time::Duration::from_secs(crate::runtime::DEFAULT_RUN_TIMEOUT_SECS);

        // Custom stdin: write prompt only when `{prompt}` is absent.
        let stdin_data = if has_prompt_token {
            None
        } else {
            Some(request.prompt.as_str())
        };
        let result =
            run_process(&spec, &run_dir, &labeled_system, stdin_data, events, cancel).await?;
        result.into_outcome(crate::runtime::DEFAULT_RUN_TIMEOUT_SECS)
    }
}

#[allow(clippy::too_many_arguments)]
fn substitute_token(
    token: &str,
    prompt: &str,
    system_file: &str,
    workspace: &str,
    bot_dir: &str,
    run_dir: &str,
    session_id: &str,
    permission: &str,
    vali_executable: &str,
) -> String {
    match token {
        "{prompt}" => prompt.to_string(),
        "{system_prompt_file}" => system_file.to_string(),
        "{workspace}" => workspace.to_string(),
        "{bot_dir}" => bot_dir.to_string(),
        "{run_dir}" => run_dir.to_string(),
        "{session_id}" => session_id.to_string(),
        "{permission}" => permission.to_string(),
        "{vali_executable}" => vali_executable.to_string(),
        other => other.to_string(),
    }
}

fn find_bot_dir(run_dir: &Path) -> Option<PathBuf> {
    for dir in run_dir.ancestors() {
        if dir.join("bot.toml").is_file() {
            return Some(dir.to_path_buf());
        }
    }
    None
}

/// Custom output normalizer: buffers raw stdout up to 1 MiB and decides at end
/// whether the output is structured JSON events or plain text.
pub struct CustomNormalizer {
    raw: Vec<u8>,
    truncated: bool,
}

impl CustomNormalizer {
    pub fn new() -> Self {
        Self {
            raw: Vec::new(),
            truncated: false,
        }
    }

    pub fn with_lines(lines: &[String]) -> Self {
        Self {
            raw: lines.join("\n").into_bytes(),
            truncated: false,
        }
    }

    /// Determine whether every non-empty line is a JSON object with a known `type`.
    pub fn is_structured(raw: &str) -> bool {
        let mut saw_any = false;
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            saw_any = true;
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                return false;
            };
            let Some(obj) = value.as_object() else {
                return false;
            };
            let Some(ty) = obj.get("type").and_then(Value::as_str) else {
                return false;
            };
            if !KNOWN_JSON_TYPES.contains(&ty) {
                return false;
            }
        }
        saw_any
    }
}

impl Default for CustomNormalizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Normalizer for CustomNormalizer {
    fn line(&mut self, line: &str, _emit: &mut dyn FnMut(RuntimeEventKind)) {
        if self.truncated {
            return;
        }
        if self.raw.len() + line.len() + 1 > MAX_ANSWER_BYTES {
            self.truncated = true;
            return;
        }
        self.raw.extend_from_slice(line.as_bytes());
        self.raw.push(b'\n');
    }

    fn finish(&mut self, emit: &mut dyn FnMut(RuntimeEventKind)) {
        let text = String::from_utf8_lossy(&self.raw).into_owned();
        if !Self::is_structured(&text) {
            // Plain text answer — emit the completed assistant message once.
            let trimmed = text.trim_end_matches(['\r', '\n']).to_string();
            if !trimmed.is_empty() {
                emit(RuntimeEventKind::AssistantMessage { text: trimmed });
            }
            return;
        }

        // Structured: run each line through the matching adapter normalizer.
        let mut pi = crate::runtime::pi::PiNormalizer::default();
        let mut oc = crate::runtime::opencode::OpenCodeNormalizer::new();
        let mut vb = crate::runtime::vibe::VibeNormalizer::default();

        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
            match ty {
                "text" | "tool_use" | "step_start" | "step_finish" | "error" => {
                    oc.line(line, emit);
                }
                "message" | "effect" => {
                    vb.line(line, emit);
                }
                _ => {
                    // Pi-shaped types (session, message_*, tool_execution_*, etc.).
                    pi.line(line, emit);
                }
            }
        }
    }

    fn session_id(&self) -> Option<String> {
        let text = String::from_utf8_lossy(&self.raw).into_owned();
        for line in text.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line.trim())
                && let Some(id) = value
                    .get("id")
                    .or_else(|| value.get("sessionID"))
                    .and_then(Value::as_str)
                && value.get("type").and_then(Value::as_str) == Some("session")
            {
                return Some(id.to_string());
            }
        }
        None
    }

    fn answer(&self) -> String {
        let text = String::from_utf8_lossy(&self.raw).into_owned();
        if !Self::is_structured(&text) {
            return text.trim_end_matches(['\r', '\n']).to_string();
        }
        // Compute the structured answer by running normalizers without emitting.
        let mut noop = |_: RuntimeEventKind| {};
        let mut pi = crate::runtime::pi::PiNormalizer::default();
        let mut oc = crate::runtime::opencode::OpenCodeNormalizer::new();
        let mut vb = crate::runtime::vibe::VibeNormalizer::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match value.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" | "tool_use" | "step_start" | "step_finish" | "error" => {
                    oc.line(line, &mut noop);
                }
                "message" | "effect" => {
                    vb.line(line, &mut noop);
                }
                _ => pi.line(line, &mut noop),
            }
        }
        if !oc.answer().is_empty() {
            return oc.answer();
        }
        if !vb.answer().is_empty() {
            return vb.answer();
        }
        pi.answer()
    }

    fn refusal(&self) -> Option<String> {
        let text = String::from_utf8_lossy(&self.raw).into_owned();
        if !Self::is_structured(&text) {
            return None;
        }
        let mut pi = crate::runtime::pi::PiNormalizer::default();
        for line in text.lines() {
            pi.line(line, &mut |_| {});
        }
        pi.refusal()
    }
}
