//! `omp` runtime adapter: session-id rules, MCP visibility, and `omp-config.yml`.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::bot::{BotConfig, PermissionMode, RuntimeKind};
use crate::runtime::process::{
    Parser, ProcessSpec, collect_mcp_servers, find_executable, run_process,
    with_vali_outbound_command,
};
use crate::runtime::{AgentRuntime, RunRequest, RuntimeContext, RuntimeEvent};

/// Nine Forseti control tools (mirrors `forseti::mcp::CONTROL_TOOLS`).
pub const FORSETI_CONTROL_TOOLS: [&str; 9] = [
    "forseti_orchestrator_workers",
    "forseti_current_tasks",
    "forseti_complete",
    "forseti_fail",
    "forseti_submit_plan",
    "forseti_submit_diff",
    "forseti_delegate",
    "forseti_start_tasks",
    "forseti_collect_tasks",
];

/// Controls only orchestrators may advertise/call.
pub const ORCHESTRATOR_ONLY_CONTROLS: [&str; 4] = [
    "forseti_orchestrator_workers",
    "forseti_delegate",
    "forseti_start_tasks",
    "forseti_collect_tasks",
];

/// Map a Forseti tool name to its OMP key: `mcp__<tool>` if the tool already
/// starts `forseti_`, otherwise `mcp__forseti_<tool>`.
pub fn omp_tool_key(tool: &str) -> String {
    if tool.starts_with("forseti_") {
        format!("mcp__{tool}")
    } else {
        format!("mcp__forseti_{tool}")
    }
}

/// `OmpRuntime` adapter.
pub struct OmpRuntime {
    pub context: RuntimeContext,
}

impl OmpRuntime {
    pub fn new(context: RuntimeContext) -> Self {
        Self { context }
    }
}

#[async_trait]
impl AgentRuntime for OmpRuntime {
    async fn validate(&self, bot: &BotConfig) -> anyhow::Result<()> {
        if bot.runtime.kind != RuntimeKind::Omp {
            anyhow::bail!("OmpRuntime cannot run runtime kind {:?}", bot.runtime.kind);
        }
        bot.validate()?;
        bot.preflight_env()?;
        find_executable("omp")
            .ok_or_else(|| anyhow::anyhow!("missing executable 'omp' on PATH"))?;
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
            let text = crate::runtime::pi::default_system_text(&request);
            crate::runtime::process::write_system_file(&run_dir, &text)?;
        }
        let system_text = std::fs::read_to_string(&system_path)?;

        let mut servers = collect_mcp_servers(&request.bot, &request);
        servers = with_vali_outbound_command(
            servers,
            &request.bot,
            request.run_id,
            &self.context.mcp_program,
        );
        let generated_dir = run_dir.join("generated");
        let session_dir = session_dir_for(&request);

        let args = build_omp_argv(
            &request,
            &system_path,
            &session_dir,
            &servers,
            &generated_dir,
        )?;

        let mut spec = ProcessSpec::new("omp", &request.bot.workspace, Parser::Omp);
        spec.args = args;
        spec.timeout = std::time::Duration::from_secs(crate::runtime::DEFAULT_RUN_TIMEOUT_SECS);
        let result = run_process(&spec, &run_dir, &system_text, None, events, cancel).await?;
        result.into_outcome(crate::runtime::DEFAULT_RUN_TIMEOUT_SECS)
    }
}

fn session_dir_for(request: &RunRequest) -> PathBuf {
    // `<bot>` is the bot's store directory (`bots/<slug>`), derived from `<run_dir>`.
    if let Some(bot_dir) = find_bot_dir(&request.run_dir) {
        return bot_dir.join("sessions");
    }
    request.run_dir.join("sessions")
}

fn find_bot_dir(run_dir: &Path) -> Option<PathBuf> {
    for dir in run_dir.ancestors() {
        if dir.join("bot.toml").is_file() {
            return Some(dir.to_path_buf());
        }
    }
    None
}

/// Stable OMP session UUID: workers use a v5 UUID from `{forseti_run_id}:{task_id}`.
pub fn omp_session_uuid(request: &RunRequest) -> Uuid {
    if let Some(att) = &request.forseti {
        let seed = format!("{}:{}", att.run_id.0, att.task_id.0);
        return Uuid::new_v5(&Uuid::NAMESPACE_OID, seed.as_bytes());
    }
    if request.session_key == "home" {
        return request.bot.id;
    }
    request.run_id
}

/// Build OMP argv, generating `.mcp.json` and `omp-config.yml` as required.
pub fn build_omp_argv(
    request: &RunRequest,
    system_path: &Path,
    session_dir: &Path,
    servers: &[crate::runtime::process::McpServerSpec],
    generated_dir: &Path,
) -> anyhow::Result<Vec<String>> {
    let perm = request.bot.runtime.permission;
    let has_forseti = request.forseti.is_some();
    let is_readonly_forseti = perm == PermissionMode::ReadOnly && has_forseti;

    let mut args: Vec<String> = vec![
        "--mode".into(),
        "json".into(),
        "--print".into(),
        "--append-system-prompt".into(),
        system_path.to_string_lossy().into_owned(),
    ];

    // `--model` only when not resuming an existing session.
    let is_resumed = request.resume_id.as_deref().is_some_and(|r| !r.is_empty());
    if !is_resumed
        && let Some(model) = &request.bot.runtime.model
        && !model.is_empty()
    {
        args.push("--model".into());
        args.push(model.clone());
    }

    args.push("--session-dir".into());
    args.push(session_dir.to_string_lossy().into_owned());
    args.push("--session-id".into());
    args.push(omp_session_uuid(request).to_string());
    args.push("--cwd".into());
    args.push(request.bot.workspace.to_string_lossy().into_owned());
    args.push("--max-time".into());
    args.push("1740".into());

    // Compute the allowed MCP set (by server name).
    let allowed_names: Vec<String> = if perm == PermissionMode::ReadOnly {
        if is_readonly_forseti {
            vec!["forseti".to_string()]
        } else {
            Vec::new()
        }
    } else {
        servers.iter().map(|s| s.name.clone()).collect()
    };
    // For ReadOnly Forseti, only forseti is allowed (no generic names).
    let allowed_specs: Vec<crate::runtime::process::McpServerSpec> =
        if perm == PermissionMode::ReadOnly {
            if is_readonly_forseti {
                servers
                    .iter()
                    .filter(|s| s.name == "forseti")
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            servers.to_vec()
        };

    let plugin_dir = generated_dir.join("omp-plugin");
    let config_path = generated_dir.join("omp-config.yml");

    let no_tools = perm == PermissionMode::ReadOnly && !has_forseti;

    if is_readonly_forseti {
        // ReadOnly Forseti: MCP allowed = forseti only; plugin-dir + config required.
        write_mcp_json(&plugin_dir, &allowed_specs)?;
        let yml =
            build_readonly_omp_config(&task_connected_tools(request), is_coordinator(request));
        write_private(&config_path, yml.as_bytes())?;
        args.push("--only-mcp".into());
        args.push("forseti".into());
        args.push("--plugin-dir".into());
        args.push(plugin_dir.to_string_lossy().into_owned());
        args.push("--config".into());
        args.push(config_path.to_string_lossy().into_owned());
        args.push("--approval-mode".into());
        args.push("always-ask".into());
    } else if no_tools {
        // ReadOnly without Forseti: `--no-tools --tools read,grep,glob`, no MCP plugin/config.
        args.push("--no-tools".into());
        args.push("--tools".into());
        args.push("read,grep,glob".into());
    } else {
        let mode = match perm {
            PermissionMode::Edit => "write",
            _ => "yolo",
        };
        args.push("--approval-mode".into());
        args.push(mode.into());
        if !allowed_names.is_empty() {
            write_mcp_json(&plugin_dir, &allowed_specs)?;
            args.push("--plugin-dir".into());
            args.push(plugin_dir.to_string_lossy().into_owned());
            args.push("--only-mcp".into());
            args.push(allowed_names.join(","));
        } else {
            // No MCP may be visible but `--no-tools` is not active.
            args.push("--only-mcp".into());
            args.push(format!("vali-none-{}", request.run_id));
        }
    }

    args.push("--".into());
    args.push(request.prompt.clone());
    Ok(args)
}

fn task_connected_tools(request: &RunRequest) -> Vec<String> {
    request
        .forseti
        .as_ref()
        .map(|att| att.allowed_tools.clone())
        .unwrap_or_default()
}

fn is_coordinator(request: &RunRequest) -> bool {
    request
        .forseti
        .as_ref()
        .map(|att| att.agent_id == "orchestrator" || att.agent_id.starts_with("orchestrator"))
        .unwrap_or(false)
}

/// Generate `<plugin_dir>/.mcp.json` with only the allowed set and unresolved `${VAR}`.
pub fn write_mcp_json(
    plugin_dir: &Path,
    servers: &[crate::runtime::process::McpServerSpec],
) -> anyhow::Result<()> {
    std::fs::create_dir_all(plugin_dir)?;
    let mut map = serde_json::Map::new();
    for server in servers {
        let value = if let Some(cmd) = &server.command {
            let mut obj = json!({
                "type": "stdio",
                "command": cmd,
                "args": server.args,
            });
            if let Some(cwd) = &server.cwd {
                obj["cwd"] = json!(cwd.to_string_lossy());
            }
            if !server.env.is_empty() {
                obj["env"] = json!(server.env);
            }
            obj
        } else if let Some(url) = &server.url {
            json!({
                "type": "http",
                "url": url,
                "headers": server.headers,
            })
        } else {
            continue;
        };
        map.insert(server.name.clone(), value);
    }
    let doc = json!({ "mcpServers": Value::Object(map) });
    write_private(&plugin_dir.join(".mcp.json"), doc.to_string().as_bytes())?;
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    crate::atomic::write_atomic(path, bytes)?;
    Ok(())
}

/// Build `omp-config.yml` deterministically using JSON string quoting (valid YAML).
pub fn build_readonly_omp_config(
    connected_tools: &[String],
    include_orchestrator_controls: bool,
) -> String {
    let mut allow: Vec<String> = vec!["read".into(), "grep".into(), "glob".into()];
    for control in FORSETI_CONTROL_TOOLS {
        if !include_orchestrator_controls && ORCHESTRATOR_ONLY_CONTROLS.contains(&control) {
            continue;
        }
        allow.push(omp_tool_key(control));
    }
    for tool in connected_tools {
        let key = omp_tool_key(tool);
        if !allow.contains(&key) {
            allow.push(key);
        }
    }
    let deny = ["bash", "eval", "edit", "write"];

    let mut out = String::new();
    out.push_str("tools:\n  approvalMode: \"always-ask\"\n  approval:\n    allow:\n");
    for key in allow {
        out.push_str(&format!("      - {}\n", yaml_quote(&key)));
    }
    out.push_str("    deny:\n");
    for key in deny {
        out.push_str(&format!("      - {}\n", yaml_quote(key)));
    }
    out
}

fn yaml_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}
