//! `vali forseti-mcp` — embedded Forseti MCP broker server over stdio.
//!
//! Ported from `forseti/src/bin/forseti-mcp.rs`. Must never write to stdout;
//! diagnostics go to stderr only. Dispatched before any terminal setup.

use std::path::PathBuf;

use forseti::{
    dispatch::RunServices, external::ExternalRuntime, mcp::BrokerMcp, plugin::McpSession,
    store::Store,
};
use rmcp::{ServiceExt, transport::io::stdio};

const USAGE: &str = "Usage: vali forseti-mcp --database <PATH> --run-id <UUID> --agent-id <ID>\n\nFlags override the environment variables FORSETI_DATABASE, FORSETI_RUN_ID, and FORSETI_AGENT_ID.";

/// Entry point for `vali forseti-mcp ...`.
pub async fn run<I, S>(args: I) -> anyhow::Result<()>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = args.into_iter().map(Into::into);
    let mut database = None;
    let mut run_id = None;
    let mut agent_id = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                eprintln!("{USAGE}");
                return Ok(());
            }
            "--database" => database = Some(PathBuf::from(next(&mut args, "--database")?)),
            "--run-id" => run_id = Some(next(&mut args, "--run-id")?),
            "--agent-id" => agent_id = Some(next(&mut args, "--agent-id")?),
            other => anyhow::bail!("unknown argument {other}\n{USAGE}"),
        }
    }

    let McpSession {
        database,
        run_id,
        agent_id,
    } = McpSession::resolve(database, run_id, agent_id)
        .map_err(|error| anyhow::anyhow!("{error}\n{USAGE}"))?;

    let store = Store::open(&database).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let server =
        BrokerMcp::new(store.clone(), run_id, agent_id).map_err(|error| anyhow::anyhow!(error))?;
    let runtime = ExternalRuntime::new(
        store.clone(),
        RunServices {
            run_id,
            dispatcher: server.broker.clone(),
        },
    );
    runtime
        .recover(run_id)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    runtime
        .pump(run_id)
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;

    let service = server
        .serve(stdio())
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    service
        .waiting()
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    Ok(())
}

fn next<I, S>(args: &mut I, flag: &str) -> anyhow::Result<String>
where
    I: Iterator<Item = S>,
    S: Into<String>,
{
    args.next()
        .map(Into::into)
        .ok_or_else(|| anyhow::anyhow!("missing value for {flag}\n{USAGE}"))
}
