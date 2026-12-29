//! `opencode` runtime adapter with per-invocation guarded plugins.
//!
//! OpenCode ignores `OPENCODE_CONFIG*` here, so isolation comes from project-local
//! plugins in `<workspace>/.opencode/plugins/vali-<invocation-uuid>/index.js`.
//! Each plugin:
//! - is marked with a header and `// bot-id: <uuid>` line,
//! - guards `setup` on `VALI_INVOCATION_ID` matching its own invocation id,
//! - registers only this invocation's agent and MCP servers via
//!   `ctx.agent.transform` / `ctx.mcp.transform`, and
//! - is deleted by a cleanup guard after exit/cancel/timeout.

use std::collections::HashSet;
use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::bot::{BotConfig, PermissionMode, RuntimeKind};
use crate::runtime::process::{
    McpServerSpec, Normalizer, Parser, ProcessSpec, collect_mcp_servers, find_executable,
    run_process,
};
use crate::runtime::{AgentRuntime, RunRequest, RuntimeContext, RuntimeEvent, RuntimeEventKind};

/// Line 1 marker for generated OpenCode plugins (shared with `store.rs`).
pub const PLUGIN_LINE_1: &str = crate::store::OPENCODE_PLUGIN_HEADER;

/// `OpenCodeRuntime` adapter.
pub struct OpenCodeRuntime {
    pub context: RuntimeContext,
}

impl OpenCodeRuntime {
    pub fn new(context: RuntimeContext) -> Self {
        Self { context }
    }
}

#[async_trait]
impl AgentRuntime for OpenCodeRuntime {
    async fn validate(&self, bot: &BotConfig) -> anyhow::Result<()> {
        if bot.runtime.kind != RuntimeKind::OpenCode {
            anyhow::bail!(
                "OpenCodeRuntime cannot run runtime kind {:?}",
                bot.runtime.kind
            );
        }
        bot.validate()?;
        bot.preflight_env()?;
        find_executable("opencode")
            .ok_or_else(|| anyhow::anyhow!("missing executable 'opencode' on PATH"))?;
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

        // Fill the `vali` outbound server command/args before building the layout;
        // `OpenCodeLayout::for_request` maps `vali` -> `vali-<short>` key.
        let servers = collect_mcp_servers(&request.bot, &request);
        let servers = crate::runtime::process::with_vali_outbound_command(
            servers,
            &request.bot,
            request.run_id,
            &self.context.mcp_program,
        );

        let layout = OpenCodeLayout::for_request(&request, &system_text, &servers);
        let plugin_dir = generate_plugin(&request, &layout)?;

        // Remove only this invocation's plugin directory on every exit path.
        let _guard = PluginCleanupGuard {
            dir: plugin_dir.clone(),
        };

        let mut spec = ProcessSpec::new("opencode", &request.bot.workspace, Parser::OpenCode);
        spec.args = build_opencode_argv(&request, &layout.agent_id);
        // OpenCode requires cwd AND PWD to match the workspace.
        spec.env.insert(
            "PWD".to_string(),
            request.bot.workspace.to_string_lossy().into_owned(),
        );
        spec.env
            .insert("VALI_INVOCATION_ID".to_string(), request.run_id.to_string());
        spec.timeout = std::time::Duration::from_secs(crate::runtime::DEFAULT_RUN_TIMEOUT_SECS);

        let result = run_process(&spec, &run_dir, &system_text, None, events, cancel).await?;
        result.into_outcome(crate::runtime::DEFAULT_RUN_TIMEOUT_SECS)
    }
}

struct PluginCleanupGuard {
    dir: PathBuf,
}

impl Drop for PluginCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Derived per-invocation identifiers for OpenCode.
#[derive(Debug, Clone)]
pub struct OpenCodeLayout {
    pub invocation_id: Uuid,
    pub short_id: String,
    pub agent_id: String,
    pub system: String,
    pub rules: Vec<Value>,
    pub mcp: Vec<(String, Value)>,
}

/// Short server-key suffix: first 8 hex chars of the invocation id.
pub fn short_invocation_id(invocation: Uuid) -> String {
    invocation.simple().to_string()[..8].to_string()
}

pub fn forseti_server_key(invocation: Uuid) -> String {
    format!("forseti-{}", short_invocation_id(invocation))
}

pub fn vali_server_key(invocation: Uuid) -> String {
    format!("vali-{}", short_invocation_id(invocation))
}

pub fn generic_server_key(invocation: Uuid, mcp_name: &str) -> String {
    format!("{}-{mcp_name}", short_invocation_id(invocation))
}

impl OpenCodeLayout {
    /// Build agent id, server keys, plugin config objects, and permission rules.
    pub fn for_request(request: &RunRequest, system_text: &str, servers: &[McpServerSpec]) -> Self {
        let invocation_id = request.run_id;
        let short = short_invocation_id(invocation_id);
        let agent_id = match &request.forseti {
            Some(att) => format!("vali-worker-{}", att.task_id.0),
            None => format!("vali-{}", request.bot.id),
        };
        let perm = request.bot.runtime.permission;

        let mut mcp = Vec::new();
        let mut rules = Vec::new();

        for server in servers {
            let key = if server.name == "forseti" {
                // Exact key stored in ForsetiAttachment.server_name (if provided).
                request
                    .forseti
                    .as_ref()
                    .map(|a| a.server_name.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| forseti_server_key(invocation_id))
            } else if server.name.starts_with("vali-") && server.command.is_some() {
                server.name.clone()
            } else if server.name == "vali" {
                vali_server_key(invocation_id)
            } else {
                generic_server_key(invocation_id, &server.name)
            };

            let is_forseti = server.name == "forseti";
            // Generic MCP registration is Edit/FullAccess only; forseti is fine in ReadOnly.
            let allow_register = is_forseti || perm != PermissionMode::ReadOnly;
            if allow_register {
                let config = opencode_mcp_config(server);
                mcp.push((key.clone(), config));
            }

            if perm == PermissionMode::ReadOnly && is_forseti {
                rules.push(json!({
                    "action": format!("{key}_*"),
                    "resource": "*",
                    "effect": "allow"
                }));
            }
        }

        match perm {
            PermissionMode::ReadOnly => {
                let mut r = vec![json!({"action": "*", "resource": "*", "effect": "deny"})];
                // Keep only forseti allows first in list order? Insert base allow rules
                // before forseti rules per plan order: deny first, then read/glob/grep, then forseti.
                r.extend([
                    json!({"action": "read", "resource": "*", "effect": "allow"}),
                    json!({"action": "glob", "resource": "*", "effect": "allow"}),
                    json!({"action": "grep", "resource": "*", "effect": "allow"}),
                ]);
                r.extend(rules);
                rules = r;
            }
            PermissionMode::Edit => {
                rules = vec![
                    json!({"action": "*", "resource": "*", "effect": "allow"}),
                    json!({"action": "shell", "resource": "*", "effect": "deny"}),
                    json!({"action": "subagent", "resource": "*", "effect": "deny"}),
                    json!({"action": "execute", "resource": "*", "effect": "deny"}),
                ];
            }
            PermissionMode::FullAccess => {
                rules = vec![json!({"action": "*", "resource": "*", "effect": "allow"})];
            }
        }

        let _ = short;
        Self {
            invocation_id,
            short_id: short,
            agent_id,
            system: system_text.to_string(),
            rules,
            mcp,
        }
    }

    /// Generate the plugin JS content (values serialized via JSON.stringify-equivalent).
    pub fn plugin_js(&self, bot_id: Uuid) -> String {
        let mut out = String::new();
        out.push_str(PLUGIN_LINE_1);
        out.push('\n');
        out.push_str(&format!("// bot-id: {bot_id}\n"));
        out.push_str("const VALI_MCP_DEFS = ");
        let defs_json = self
            .mcp
            .iter()
            .map(|(k, v)| {
                format!(
                    "  [{}, {}]",
                    js_str(k),
                    serde_json::to_string(v).unwrap_or_else(|_| "{}".into())
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        out.push_str(&format!("[\n{defs_json}\n];\n\n"));
        out.push_str(&format!(
            "const VALI_RULES = {};\n",
            serde_json::to_string(&self.rules).unwrap_or_else(|_| "[]".into())
        ));
        out.push_str(&format!("const VALI_SYSTEM = {};\n", js_str(&self.system)));
        out.push_str(&format!(
            "const VALI_AGENT_ID = {};\n",
            js_str(&self.agent_id)
        ));

        out.push_str(&format!(
            "export default {{\n  id: {},\n  async setup(ctx) {{\n",
            js_str(&format!("vali-{}", self.invocation_id))
        ));
        out.push_str(&format!(
            "    if (process.env.VALI_INVOCATION_ID !== {}) return;\n",
            js_str(&self.invocation_id.to_string())
        ));
        out.push_str(
            "    const resolveRefs = (text) => text.replace(/\\$\\{([^}]+)\\}/g, (whole, name) => {\n      if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) return whole;\n      const value = process.env[name];\n      if (value === undefined) throw new Error(`vali plugin: env ${name} is not set`);\n      return value;\n    });\n",
        );
        out.push_str("    if (VALI_MCP_DEFS.length > 0) {\n");
        out.push_str("      await ctx.mcp.transform((editor) => {\n");
        out.push_str("        for (const [name, template] of VALI_MCP_DEFS) {\n");
        out.push_str("          const cfg = JSON.parse(JSON.stringify(template));\n");
        out.push_str(
            "          if (cfg.type === 'local') {\n            cfg.command = cfg.command.map((part, idx) => idx === 0 ? part : resolveRefs(part));\n            if (cfg.environment) { const env = {}; for (const [k, v] of Object.entries(cfg.environment)) env[k] = resolveRefs(v); cfg.environment = env; }\n          } else if (cfg.type === 'remote') {\n            cfg.url = resolveRefs(cfg.url);\n            if (cfg.headers) { const headers = {}; for (const [k, v] of Object.entries(cfg.headers)) headers[k] = resolveRefs(v); cfg.headers = headers; }\n          }\n",
        );
        out.push_str("          editor.set(name, cfg);\n");
        out.push_str("        }\n      });\n    }\n");
        out.push_str("    await ctx.agent.transform((editor) => {\n");
        out.push_str("      editor.update(VALI_AGENT_ID, (agent) => {\n");
        out.push_str("        agent.name = VALI_AGENT_ID;\n        agent.mode = 'primary';\n");
        out.push_str(
            "        agent.system = VALI_SYSTEM;\n        agent.permissions = VALI_RULES;\n",
        );
        out.push_str("      });\n    });\n  },\n};\n");
        out
    }
}

fn js_str(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}

/// Build the MCP server config object for `ctx.mcp.transform` (`editor.set`).
pub fn opencode_mcp_config(server: &McpServerSpec) -> Value {
    if let Some(cmd) = &server.command {
        let mut command = vec![cmd.clone()];
        command.extend(server.args.iter().cloned());
        let mut obj = json!({
            "type": "local",
            "command": command,
            "codemode": false,
        });
        if let Some(cwd) = &server.cwd {
            obj["cwd"] = json!(cwd.to_string_lossy());
        }
        if !server.env.is_empty() {
            obj["environment"] = json!(server.env);
        }
        obj
    } else if let Some(url) = &server.url {
        json!({
            "type": "remote",
            "url": url,
            "headers": server.headers,
            "oauth": false,
            "codemode": false,
        })
    } else {
        json!({"type": "local", "command": []})
    }
}

/// Build `opencode run ...` argv.
pub fn build_opencode_argv(request: &RunRequest, agent_id: &str) -> Vec<String> {
    let mut args = vec![
        "run".to_string(),
        "--standalone".to_string(),
        "--format".to_string(),
        "json".to_string(),
        "--agent".to_string(),
        agent_id.to_string(),
    ];
    if let Some(model) = &request.bot.runtime.model
        && !model.is_empty()
    {
        args.push("--model".into());
        args.push(model.clone());
    }
    if let Some(session) = request.resume_id.as_deref() {
        if !session.is_empty() {
            args.push("--session".into());
            args.push(session.to_string());
        } else if request.bot.runtime.model.is_some() {
            args.push("--title".into());
            args.push(request.bot.name.clone());
        }
    } else {
        args.push("--title".into());
        args.push(request.bot.name.clone());
    }
    if request.bot.runtime.permission == PermissionMode::FullAccess {
        args.push("--auto".into());
    }
    args.push("--".into());
    args.push(request.prompt.clone());
    args
}

/// Generate `<workspace>/.opencode/plugins/vali-<invocation-uuid>/index.js`.
pub fn generate_plugin(request: &RunRequest, layout: &OpenCodeLayout) -> anyhow::Result<PathBuf> {
    let dir = request
        .bot
        .workspace
        .join(".opencode")
        .join("plugins")
        .join(format!("vali-{}", layout.invocation_id));
    std::fs::create_dir_all(&dir)?;
    crate::atomic::create_private_dir(&dir)?;
    crate::atomic::write_atomic(
        &dir.join("index.js"),
        layout.plugin_js(request.bot.id).as_bytes(),
    )?;
    Ok(dir)
}

/// OpenCode JSON event normalizer.
#[derive(Default)]
pub struct OpenCodeNormalizer {
    session_id: Option<String>,
    texts: Vec<String>,
    seen_tools: HashSet<String>,
    refusal: Option<String>,
}

impl OpenCodeNormalizer {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Normalizer for OpenCodeNormalizer {
    fn line(&mut self, line: &str, emit: &mut dyn FnMut(RuntimeEventKind)) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            emit(RuntimeEventKind::Diagnostic {
                message: format!("ignored non-JSON opencode line ({} bytes)", line.len()),
            });
            return;
        };
        if let Some(sid) = value.get("sessionID").and_then(Value::as_str) {
            self.session_id = Some(sid.to_string());
        }
        let Some(etype) = value.get("type").and_then(Value::as_str) else {
            return;
        };
        match etype {
            "text" => {
                let text = value
                    .get("part")
                    .and_then(|p| p.get("text"))
                    .or_else(|| value.get("part").and_then(|p| p.get("content")))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !text.is_empty() {
                    self.texts.push(text.to_string());
                    emit(RuntimeEventKind::AssistantMessage {
                        text: text.to_string(),
                    });
                }
            }
            "tool_use" => {
                let part = value.get("part").cloned().unwrap_or(Value::Null);
                let call_id = part
                    .get("callID")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let tool = part
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let state = part.get("state").cloned().unwrap_or(Value::Null);
                let status = state
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running");
                if matches!(status, "completed" | "error") {
                    if !self.seen_tools.contains(&format!("done:{call_id}")) {
                        self.seen_tools.insert(format!("done:{call_id}"));
                        let input = state
                            .get("input")
                            .map(|v| v.to_string())
                            .unwrap_or_default();
                        if status == "completed" {
                            emit(RuntimeEventKind::ToolStarted {
                                name: tool.clone(),
                                args: input,
                            });
                        }
                        let is_error = status == "error";
                        let output = if is_error {
                            state
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("tool error")
                                .to_string()
                        } else {
                            state
                                .get("output")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .unwrap_or_else(|| {
                                    state
                                        .get("output")
                                        .map(|v| v.to_string())
                                        .unwrap_or_default()
                                })
                        };
                        emit(RuntimeEventKind::ToolFinished {
                            name: tool,
                            result: output,
                            is_error,
                        });
                    }
                } else if !self.seen_tools.contains(&call_id) {
                    self.seen_tools.insert(call_id);
                    let input = state
                        .get("input")
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "{}".into());
                    emit(RuntimeEventKind::ToolStarted {
                        name: tool,
                        args: input,
                    });
                }
            }
            "step_start" | "step_finish" => {
                // Lifecycle metadata; no action needed.
            }
            "error" => {
                let msg = value
                    .get("error")
                    .and_then(|e| {
                        e.get("data")
                            .and_then(|d| d.get("message"))
                            .or_else(|| e.get("message"))
                    })
                    .or_else(|| value.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_string();
                emit(RuntimeEventKind::Error {
                    message: msg.clone(),
                });
                let lname = value
                    .get("error")
                    .and_then(Value::as_object)
                    .map(|err| {
                        let mut parts = Vec::new();
                        for candidate in [
                            err.get("name").and_then(Value::as_str),
                            err.get("type").and_then(Value::as_str),
                            err.get("data")
                                .and_then(|d| d.get("type"))
                                .and_then(Value::as_str),
                        ]
                        .into_iter()
                        .flatten()
                        {
                            parts.push(candidate.to_ascii_lowercase());
                        }
                        parts.join(" ")
                    })
                    .unwrap_or_default();
                if lname.contains("permission")
                    || lname.contains("denied")
                    || lname.contains("reject")
                {
                    self.refusal = Some(msg);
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
