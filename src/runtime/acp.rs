//! ACP (Agent Client Protocol) runtime adapter.
//!
//! Runs a Vali bot on top of an external ACP agent subprocess (for example
//! `claude-code-acp`, `codex-acp`, `gemini --experimental-acp`, `forseti-acp`,
//! or another `vali acp --bot <slug>`). Configured via `[runtime.custom]`
//! `program` and `args` with `kind = "acp"` in `bot.toml`.

use agent_client_protocol::v1::schema;
use async_trait::async_trait;
use tokio::sync::{mpsc, watch};

use forseti::acp::{AcpClientEvent, run_acp_prompt};
use forseti::model::AcpConfig;

use crate::bot::{BotConfig, CustomCommand, PermissionMode, RuntimeKind};
use crate::runtime::process::find_executable;
use crate::runtime::{
    AgentRuntime, DEFAULT_RUN_TIMEOUT_SECS, RunOutcome, RunRequest, RuntimeContext, RuntimeEvent,
    RuntimeEventKind,
};

pub struct AcpRuntime {
    pub context: RuntimeContext,
}

impl AcpRuntime {
    pub fn new(context: RuntimeContext) -> Self {
        Self { context }
    }
}

/// Strip Custom-runtime `{prompt}` placeholders so prompt text never leaks into argv.
fn clean_acp_args(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|arg| !arg.contains("{prompt}"))
        .cloned()
        .collect()
}

fn build_stdio_mcp_servers(bot: &BotConfig) -> Vec<schema::McpServer> {
    bot.runtime
        .mcp_servers
        .iter()
        .filter_map(|server| match server {
            crate::bot::McpServer::stdio {
                name,
                command,
                args,
                env,
                ..
            } => {
                let env_vars = env
                    .iter()
                    .map(|(key, value)| schema::EnvVariable::new(key.clone(), value.clone()))
                    .collect::<Vec<_>>();
                Some(schema::McpServer::Stdio(
                    schema::McpServerStdio::new(name.clone(), command.clone())
                        .args(args.clone())
                        .env(env_vars),
                ))
            }
            _ => None,
        })
        .collect()
}

#[async_trait]
impl AgentRuntime for AcpRuntime {
    async fn validate(&self, bot: &BotConfig) -> anyhow::Result<()> {
        if bot.runtime.kind != RuntimeKind::Acp {
            anyhow::bail!("AcpRuntime cannot run runtime kind {:?}", bot.runtime.kind);
        }
        bot.validate()?;
        bot.preflight_env()?;
        let custom: CustomCommand = bot
            .runtime
            .custom
            .as_ref()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("ACP command missing"))?;
        if find_executable(&custom.program.to_string_lossy()).is_none() {
            anyhow::bail!(
                "missing executable '{}' for ACP bot",
                custom.program.display()
            );
        }
        Ok(())
    }

    async fn execute(
        &self,
        request: RunRequest,
        events: mpsc::Sender<RuntimeEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> anyhow::Result<RunOutcome> {
        let custom = request
            .bot
            .runtime
            .custom
            .clone()
            .ok_or_else(|| anyhow::anyhow!("ACP command missing"))?;
        let args = clean_acp_args(&custom.args);
        let system_prompt = std::fs::read_to_string(request.run_dir.join("system.md"))
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());

        let config = AcpConfig {
            command: custom.program.to_string_lossy().into_owned(),
            args,
            auto_approve: !matches!(request.bot.runtime.permission, PermissionMode::ReadOnly),
            timeout_secs: DEFAULT_RUN_TIMEOUT_SECS,
            ..Default::default()
        };
        let mcp_servers = build_stdio_mcp_servers(&request.bot);
        let (client_tx, mut client_rx) = mpsc::unbounded_channel::<AcpClientEvent>();
        let forward_events = events.clone();
        let forward_task = tokio::spawn(async move {
            while let Some(event) = client_rx.recv().await {
                let kind = match event {
                    AcpClientEvent::Delta(text) => RuntimeEventKind::AssistantDelta { text },
                    AcpClientEvent::ToolCall { title, status } => RuntimeEventKind::Diagnostic {
                        message: format!("ACP tool {title}: {status}"),
                    },
                };
                if forward_events
                    .send(RuntimeEvent::now(0, kind))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let prompt_blocks = vec![schema::ContentBlock::Text(schema::TextContent::new(
            request.prompt.clone(),
        ))];
        let turn_future = run_acp_prompt(
            &config,
            &request.bot.workspace,
            mcp_servers,
            system_prompt.as_deref(),
            prompt_blocks,
            Some(client_tx),
        );

        let result = {
            let mut turn_future = std::pin::pin!(turn_future);
            tokio::select! {
                biased;
                _ = cancel.changed() => None,
                outcome = &mut turn_future => Some(outcome),
            }
        };
        // `turn_future` is dropped at the block boundary above, releasing `client_tx`
        // and killing the ACP subprocess, which lets the forwarder drain and exit.
        let _ = forward_task.await;

        let Some(result) = result else {
            // Dropping `turn_future` already terminated the ACP child process group.
            return Ok(RunOutcome::default());
        };
        let outcome = result.map_err(|error| anyhow::anyhow!(error))?;
        if !outcome.text.trim().is_empty() {
            let _ = events
                .send(RuntimeEvent::now(
                    0,
                    RuntimeEventKind::AssistantMessage {
                        text: outcome.text.clone(),
                    },
                ))
                .await;
        }
        match outcome.stop_reason {
            schema::StopReason::EndTurn => Ok(RunOutcome {
                answer: outcome.text,
                ..Default::default()
            }),
            schema::StopReason::Refusal => Ok(RunOutcome {
                refusal: Some(if outcome.text.is_empty() {
                    "ACP agent refused".to_owned()
                } else {
                    outcome.text
                }),
                ..Default::default()
            }),
            schema::StopReason::Cancelled => Ok(RunOutcome::default()),
            other => Err(anyhow::anyhow!(
                "ACP turn ended with {other:?}: {}",
                outcome.text
            )),
        }
    }
}
