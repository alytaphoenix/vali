//! Mistral Vibe adapter: streaming entries, export.json, and `.vibe/config.toml`.

use std::collections::BTreeSet;
use std::path::Path;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::bot::{BotConfig, McpServer, PermissionMode, RuntimeKind};
use crate::runtime::process::{
    Normalizer, Parser, ProcessSpec, find_executable, has_enabled_outbound, run_process,
};
use crate::runtime::{AgentRuntime, RunRequest, RuntimeContext, RuntimeEvent, RuntimeEventKind};

/// `VibeRuntime` adapter.
pub struct VibeRuntime {
    pub context: RuntimeContext,
}

impl VibeRuntime {
    pub fn new(context: RuntimeContext) -> Self {
        Self { context }
    }
}

#[async_trait]
impl AgentRuntime for VibeRuntime {
    async fn validate(&self, bot: &BotConfig) -> anyhow::Result<()> {
        if bot.runtime.kind != RuntimeKind::Vibe {
            anyhow::bail!("VibeRuntime cannot run runtime kind {:?}", bot.runtime.kind);
        }
        bot.validate()?;
        bot.preflight_env()?;
        // Reject unsupported multi-secret/multi-variable MCP configurations pre-launch.
        for server in &bot.runtime.mcp_servers {
            match server {
                McpServer::http { name, headers, .. } => {
                    let var_count = count_var_headers(headers);
                    if var_count > 1 {
                        anyhow::bail!(
                            "vibe MCP server '{name}' has {var_count} variable-bearing headers; vibe supports at most one"
                        );
                    }
                    for (hname, value) in headers {
                        if has_env_ref(value) {
                            let refs = crate::bot::find_env_refs(value)
                                .map_err(|e| anyhow::anyhow!("header {hname}: {e}"))?;
                            if refs.len() != 1 {
                                anyhow::bail!(
                                    "vibe MCP server '{name}' header '{hname}' must reference at most one variable"
                                );
                            }
                        }
                    }
                }
                McpServer::stdio { .. } => {}
            }
        }
        find_executable("vibe")
            .ok_or_else(|| anyhow::anyhow!("missing executable 'vibe' on PATH"))?;
        Ok(())
    }

    async fn execute(
        &self,
        request: RunRequest,
        events: mpsc::Sender<RuntimeEvent>,
        cancel: watch::Receiver<bool>,
    ) -> anyhow::Result<crate::runtime::RunOutcome> {
        let run_dir = request.run_dir.clone();
        std::fs::create_dir_all(&run_dir)?;
        let system_path = run_dir.join("system.md");
        if !system_path.exists() {
            crate::runtime::process::write_system_file(
                &run_dir,
                &crate::runtime::pi::default_system_text(&request),
            )?;
        }
        let system_text = std::fs::read_to_string(&system_path)?;

        // Delete any stale export directory before launching.
        let export_dir = run_dir.join("export");
        if export_dir.exists() {
            std::fs::remove_dir_all(&export_dir)?;
        }

        let generated_dir = run_dir.join("generated");
        let vibe_add_dir = generated_dir.join("vibe");
        std::fs::create_dir_all(&vibe_add_dir)?;

        let args = build_vibe_argv(&request, &system_path, &vibe_add_dir, &generated_dir)?;
        if request.bot.runtime.permission != PermissionMode::ReadOnly
            && crate::runtime::process::has_enabled_outbound(&request.bot)
        {
            let cfg_path = vibe_add_dir.join(".vibe").join("config.toml");
            let mut cfg = std::fs::read_to_string(&cfg_path)?;
            let program = self.context.mcp_program.to_string_lossy();
            cfg.push_str(&format!(
                "[[mcp_servers]]\nname = \"vali\"\ntransport = \"stdio\"\ncommand = {}\nargs = [\"webhook-mcp\", \"--bot-id\", \"{}\", \"--run-id\", \"{}\"]\n\n",
                toml_str(&program),
                request.bot.id,
                request.run_id
            ));
            crate::atomic::write_atomic(&cfg_path, cfg.as_bytes())?;
        }
        let env = build_vibe_env(&request);

        let mut spec = ProcessSpec::new("vibe", &request.bot.workspace, Parser::Vibe);
        spec.args = args;
        spec.env = env;
        spec.timeout = std::time::Duration::from_secs(crate::runtime::DEFAULT_RUN_TIMEOUT_SECS);

        let mut result = run_process(&spec, &run_dir, &system_text, None, events, cancel).await?;

        // Prefer session_id/outcome/error from export.json per plan §4.
        let export_path = export_dir.join("export.json");
        let mut export_session = None;
        if let Ok(text) = std::fs::read_to_string(&export_path)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
        {
            export_session = value
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let outcome = value.get("outcome").and_then(Value::as_str);
            if outcome != Some("finished") && !result.cancelled {
                let err_msg = value
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if result.refusal.is_none() {
                    result.exit_code = Some(result.exit_code.unwrap_or(1).max(1));
                    result.stderr_tail = err_msg.unwrap_or_else(|| {
                        format!("vibe export outcome is {:?}, expected 'finished'", outcome)
                    });
                }
            }
        }
        if export_session.is_some() {
            result.session_id = export_session;
        }
        result.into_outcome(crate::runtime::DEFAULT_RUN_TIMEOUT_SECS)
    }
}

/// Build Vibe argv per plan §4.
pub fn build_vibe_argv(
    request: &RunRequest,
    system_path: &Path,
    vibe_add_dir: &Path,
    generated_dir: &Path,
) -> anyhow::Result<Vec<String>> {
    let perm = request.bot.runtime.permission;
    let has_mcp = vibe_has_mcp(request);

    let mut args: Vec<String> = vec![
        "--prompt".into(),
        request.prompt.clone(),
        "--output".into(),
        "streaming".into(),
        "--output-dir".into(),
        request
            .run_dir
            .join("export")
            .to_string_lossy()
            .into_owned(),
        "--workdir".into(),
        request.bot.workspace.to_string_lossy().into_owned(),
        "--system-prompt-file".into(),
        system_path.to_string_lossy().into_owned(),
        "--add-dir".into(),
        vibe_add_dir.to_string_lossy().into_owned(),
        "--time-limit".into(),
        "1740".into(),
    ];

    // Session selection: home -> bot UUID on first run, --resume afterward;
    // workers -> task session mapping.
    let resume_id = request.resume_id.as_deref().filter(|s| !s.is_empty());
    let use_resume = match request.session_key.as_str() {
        "home" => resume_id.is_some(),
        _ if request.forseti.is_some() => resume_id.is_some(),
        _ => false,
    };

    if use_resume {
        args.push("--resume".into());
        args.push(resume_id.unwrap().to_string());
        // `--model` is never passed with `--resume`.
    } else {
        let sid = if request.session_key == "home" {
            request.bot.id
        } else if let Some(att) = &request.forseti {
            Uuid::new_v5(
                &Uuid::NAMESPACE_OID,
                format!("vibe:{}:{}", att.run_id.0, att.task_id.0).as_bytes(),
            )
        } else {
            request.run_id
        };
        args.push("--session-id".into());
        args.push(sid.to_string());
        if let Some(model) = &request.bot.runtime.model
            && !model.is_empty()
        {
            args.push("--model".into());
            args.push(model.clone());
        }
    }

    // Permission flags + config.
    match perm {
        PermissionMode::ReadOnly => {
            args.push("--approval-policy".into());
            args.push("ask".into());
            for tool in readonly_enabled_tools(request) {
                args.push("--enabled-tools".into());
                args.push(tool);
            }
        }
        PermissionMode::Edit => {
            if has_mcp {
                args.push("--auto-approve".into());
            } else {
                args.push("--approval-policy".into());
                args.push("accept-edits".into());
            }
        }
        PermissionMode::FullAccess => {
            args.push("--auto-approve".into());
        }
    }

    write_vibe_config(request, generated_dir, vibe_add_dir, has_mcp)?;
    Ok(args)
}

fn vibe_has_mcp(request: &RunRequest) -> bool {
    if request.forseti.is_some() {
        return true;
    }
    if request.bot.runtime.permission != PermissionMode::ReadOnly {
        if !request.bot.runtime.mcp_servers.is_empty() {
            return true;
        }
        if has_enabled_outbound(&request.bot) {
            return true;
        }
    }
    false
}

fn readonly_enabled_tools(request: &RunRequest) -> Vec<String> {
    let mut tools = vec![
        "read_file".to_string(),
        "grep".to_string(),
        "skill".to_string(),
    ];
    if let Some(att) = &request.forseti {
        for t in &att.allowed_tools {
            let name = forseti_tool_name(t);
            if !tools.contains(&name) {
                tools.push(name);
            }
        }
    }
    tools
}

fn forseti_tool_name(tool: &str) -> String {
    if tool.starts_with("forseti_") {
        tool.to_string()
    } else {
        format!("forseti_{tool}")
    }
}

/// Build Vibe environment: `VIBE_ENABLE_MCP=0` only when no MCP may be visible,
/// never for a Forseti worker.
pub fn build_vibe_env(request: &RunRequest) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    if !vibe_has_mcp(request) {
        env.insert("VIBE_ENABLE_MCP".into(), "0".into());
    }
    env
}

fn has_env_ref(value: &str) -> bool {
    value.contains("${")
}

fn count_var_headers(headers: &std::collections::BTreeMap<String, String>) -> usize {
    headers.values().filter(|v| has_env_ref(v)).count()
}

/// Generate `<vibe_add_dir>/.vibe/config.toml` plus any stdio env wrapper scripts.
pub fn write_vibe_config(
    request: &RunRequest,
    generated_dir: &Path,
    vibe_add_dir: &Path,
    has_mcp: bool,
) -> anyhow::Result<()> {
    let perm = request.bot.runtime.permission;
    let dot_vibe = vibe_add_dir.join(".vibe");
    std::fs::create_dir_all(&dot_vibe)?;
    let config_path = dot_vibe.join("config.toml");
    let mut out = String::new();

    if perm == PermissionMode::Edit && has_mcp {
        out.push_str("disabled_tools = [\"bash\"]\n");
        out.push_str("enable_subagents = false\n\n");
        out.push_str("[tools.bash]\npermission = \"never\"\n\n");
    }

    // Tool permissions.
    match perm {
        PermissionMode::ReadOnly => {
            for tool in readonly_enabled_tools(request) {
                out.push_str(&format!("[tools.{tool}]\npermission = \"always\"\n\n"));
            }
            for tool in ["bash", "write_file", "edit"] {
                out.push_str(&format!("[tools.{tool}]\npermission = \"never\"\n\n"));
            }
        }
        PermissionMode::Edit => {
            out.push_str("[tools.write_file]\npermission = \"always\"\n\n");
            out.push_str("[tools.edit]\npermission = \"always\"\n\n");
        }
        PermissionMode::FullAccess => {}
    }

    // MCP server tables.
    let mut mcp_servers: Vec<(&McpServer, String)> = Vec::new();
    if perm != PermissionMode::ReadOnly {
        for server in &request.bot.runtime.mcp_servers {
            mcp_servers.push((server, server.name().to_string()));
        }
    }

    let mut forseti_server: Option<(&crate::runtime::ForsetiAttachment, String)> = None;
    if let Some(att) = &request.forseti {
        forseti_server = Some((att, "forseti".to_string()));
    }

    if let Some((att, name)) = forseti_server {
        let (program, args) = att.mcp_command_and_args();
        out.push_str("[[mcp_servers]]\n");
        out.push_str(&format!("name = {}\n", toml_str(&name)));
        out.push_str("transport = \"stdio\"\n");
        out.push_str(&format!(
            "command = {}\n",
            toml_str(&program.to_string_lossy())
        ));
        out.push_str(&format!("args = {}\n", toml_str_array(&args)));
        out.push('\n');
    }

    for (server, name) in &mcp_servers {
        match server {
            McpServer::stdio {
                command,
                args,
                cwd,
                env,
                ..
            } => {
                let has_var_env = env.values().any(|v| has_env_ref(v));
                if has_var_env {
                    // Owner-only wrapper script; never materialize secrets to disk.
                    let wrapper = generated_dir.join(format!("vibe-mcp-{name}.sh"));
                    let script = build_vibe_env_wrapper(command, env);
                    crate::atomic::write_atomic(&wrapper, script.as_bytes())?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))?;
                    }
                    out.push_str("[[mcp_servers]]\n");
                    out.push_str(&format!("name = {}\n", toml_str(name)));
                    out.push_str("transport = \"stdio\"\n");
                    out.push_str(&format!(
                        "command = {}\n",
                        toml_str(&wrapper.to_string_lossy())
                    ));
                    out.push_str(&format!("args = {}\n", toml_str_array(args)));
                    if let Some(cwd) = cwd {
                        out.push_str(&format!("cwd = {}\n", toml_str(&cwd.to_string_lossy())));
                    }
                    // Retain only static env entries.
                    let static_env: Vec<(&String, &String)> =
                        env.iter().filter(|(_, v)| !has_env_ref(v)).collect();
                    if !static_env.is_empty() {
                        out.push_str("\n[mcp_servers.env]\n");
                        for (k, v) in static_env {
                            out.push_str(&format!("{} = {}\n", toml_str(k), toml_str(v)));
                        }
                    }
                    out.push('\n');
                } else {
                    out.push_str("[[mcp_servers]]\n");
                    out.push_str(&format!("name = {}\n", toml_str(name)));
                    out.push_str("transport = \"stdio\"\n");
                    out.push_str(&format!("command = {}\n", toml_str(command)));
                    out.push_str(&format!("args = {}\n", toml_str_array(args)));
                    if let Some(cwd) = cwd {
                        out.push_str(&format!("cwd = {}\n", toml_str(&cwd.to_string_lossy())));
                    }
                    if !env.is_empty() {
                        out.push_str("\n[mcp_servers.env]\n");
                        for (k, v) in env {
                            out.push_str(&format!("{} = {}\n", toml_str(k), toml_str(v)));
                        }
                    }
                    out.push('\n');
                }
            }
            McpServer::http { url, headers, .. } => {
                out.push_str("[[mcp_servers]]\n");
                out.push_str(&format!("name = {}\n", toml_str(name)));
                out.push_str("transport = \"http\"\n");
                out.push_str(&format!("url = {}\n", toml_str(url)));

                let mut static_headers = Vec::new();
                let mut var_header: Option<(&String, &String)> = None;
                for (k, v) in headers {
                    if has_env_ref(v) {
                        if var_header.is_some() {
                            anyhow::bail!(
                                "vibe MCP '{name}' has more than one variable-bearing header"
                            );
                        }
                        var_header = Some((k, v));
                    } else {
                        static_headers.push((k, v));
                    }
                }
                if !static_headers.is_empty() {
                    out.push_str("\n[mcp_servers.headers]\n");
                    for (k, v) in static_headers {
                        out.push_str(&format!("{} = {}\n", toml_str(k), toml_str(v)));
                    }
                }
                if let Some((hname, hval)) = var_header {
                    let (prefix, var_name, suffix) = parse_single_var_header(hval)
                        .map_err(|e| anyhow::anyhow!("vibe header '{hname}': {e}"))?;
                    out.push_str("\n[mcp_servers.auth]\n");
                    out.push_str("type = \"static\"\n");
                    out.push_str(&format!("api_key_env = {}\n", toml_str(&var_name)));
                    out.push_str(&format!("api_key_header = {}\n", toml_str(hname)));
                    out.push_str(&format!(
                        "api_key_format = {}\n",
                        toml_str(&format!("{prefix}{{token}}{suffix}"))
                    ));
                }
                out.push('\n');
            }
        }
    }

    crate::atomic::write_atomic(&config_path, out.as_bytes())?;
    Ok(())
}

/// Build the shell wrapper: shell-escaped command, `export KEY="${VAR}"` lines
/// containing variable references only, then `exec <original-command> "$@"`.
pub fn build_vibe_env_wrapper(
    command: &str,
    env: &std::collections::BTreeMap<String, String>,
) -> String {
    let escaped = command
        .split_whitespace()
        .map(|tok| shell_escape::escape(tok.into()).into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = String::from("#!/bin/sh\n");
    // Export variable-bearing env entries using their reference expressions.
    for (key, value) in env {
        if has_env_ref(value) {
            out.push_str(&format!("export {}=\"{}\"\n", key, value));
        }
    }
    out.push_str(&format!("exec {} \"$@\"\n", escaped));
    out
}

fn parse_single_var_header(value: &str) -> Result<(String, String, String), String> {
    let start = value
        .find("${")
        .ok_or_else(|| "expected ${VAR}".to_string())?;
    let end_rel = value[start..]
        .find('}')
        .ok_or_else(|| "unclosed ${VAR}".to_string())?;
    let end = start + end_rel;
    let var = &value[start + 2..end];
    if !var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || var.is_empty() {
        return Err(format!("invalid variable name '{var}'"));
    }
    Ok((
        value[..start].to_string(),
        var.to_string(),
        value[end + 1..].to_string(),
    ))
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

fn toml_str_array(items: &[String]) -> String {
    let arr: Vec<String> = items.iter().map(|s| toml_str(s)).collect();
    format!("[{}]", arr.join(", "))
}

/// Vibe 2.23+ streaming normalizer (`type:"message"` and `type:"effect"`).
#[derive(Default)]
pub struct VibeNormalizer {
    session_id: Option<String>,
    texts: Vec<String>,
    refusal: Option<String>,
    seen_effects: BTreeSet<String>,
}

impl Normalizer for VibeNormalizer {
    fn line(&mut self, line: &str, emit: &mut dyn FnMut(RuntimeEventKind)) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            emit(RuntimeEventKind::Diagnostic {
                message: format!("ignored non-JSON vibe line ({} bytes)", line.len()),
            });
            return;
        };
        if let Some(sid) = value
            .get("session_id")
            .or_else(|| value.get("sessionId"))
            .and_then(Value::as_str)
        {
            self.session_id = Some(sid.to_string());
        }
        let Some(etype) = value.get("type").and_then(Value::as_str) else {
            return;
        };
        match etype {
            "message" => {
                let role = value
                    .get("role")
                    .or_else(|| value.get("message").and_then(|m| m.get("role")))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let msg = value.get("message").unwrap_or(&value);
                let text = vibe_text_content(msg.get("content").unwrap_or(&Value::Null));
                if (role == "assistant" || role.is_empty()) && !text.is_empty() {
                    self.texts.push(text.clone());
                    emit(RuntimeEventKind::AssistantMessage { text });
                }
            }
            "effect" => {
                let detail = value.get("detail").cloned().unwrap_or(Value::Null);
                let state = value.get("state").cloned().unwrap_or(Value::Null);
                let tool = detail
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let id = value
                    .get("id")
                    .or_else(|| detail.get("id"))
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                let effect_key = format!(
                    "{}:{}",
                    id,
                    detail
                        .get("callId")
                        .map(|v| v.to_string())
                        .unwrap_or_default()
                );
                let input = detail
                    .get("input")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "{}".into());
                let status = state
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running");

                if !self.seen_effects.contains(&effect_key) || effect_key == ":" {
                    self.seen_effects.insert(effect_key);
                    emit(RuntimeEventKind::ToolStarted {
                        name: tool.clone(),
                        args: input,
                    });
                }

                if matches!(status, "completed" | "success" | "ok") {
                    let output = state
                        .get("output")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            state
                                .get("output")
                                .map(|v| v.to_string())
                                .unwrap_or_default()
                        });
                    emit(RuntimeEventKind::ToolFinished {
                        name: tool.clone(),
                        result: output,
                        is_error: false,
                    });
                } else if matches!(status, "error" | "failed" | "denied" | "rejected") {
                    let decision = state.get("decision").and_then(Value::as_str).unwrap_or("");
                    let err = structured_vibe_error(&state);
                    let denied = status == "denied"
                        || status == "rejected"
                        || decision.eq_ignore_ascii_case("deny")
                        || decision.eq_ignore_ascii_case("reject")
                        || contains_denial_marker(&state);
                    if denied {
                        let reason = if err.is_empty() {
                            format!("tool '{tool}' was denied")
                        } else {
                            err.clone()
                        };
                        self.refusal = Some(reason.clone());
                        emit(RuntimeEventKind::ApprovalRequired { reason });
                    }
                    emit(RuntimeEventKind::ToolFinished {
                        name: tool,
                        result: if err.is_empty() {
                            format!("denied: {decision}")
                        } else {
                            err
                        },
                        is_error: true,
                    });
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self, _emit: &mut dyn FnMut(RuntimeEventKind)) {}

    fn session_id(&self) -> Option<String> {
        self.session_id.clone()
    }

    fn answer(&self) -> String {
        self.texts.join("\n")
    }

    fn refusal(&self) -> Option<String> {
        self.refusal.clone()
    }
}

fn vibe_text_content(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(arr) = content.as_array() {
        let mut out = String::new();
        for block in arr {
            if let Some(t) = block.get("text").and_then(Value::as_str) {
                out.push_str(t);
            }
        }
        return out;
    }
    String::new()
}

fn contains_denial_marker(state: &Value) -> bool {
    let text = state.to_string().to_ascii_lowercase();
    [
        "permission denied",
        "tool denied",
        "user denied",
        "explicitly denied",
        "denied by policy",
        "approval denied",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn structured_vibe_error(state: &Value) -> String {
    if let Some(err) = state.get("error") {
        if let Some(msg) = err.get("message").and_then(Value::as_str) {
            return msg.to_string();
        }
        if let Some(s) = err.as_str() {
            return s.to_string();
        }
    }
    state
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}
