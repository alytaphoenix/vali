//! `vali acp` — ACP (Agent Client Protocol) server over stdio for Vali bots.
//!
//! Exposes Vali bots as ACP agents so Forseti (via an ACP `AgentDefinition`),
//! another Vali bot (via `RuntimeKind::Acp`), or any ACP client can drive them
//! using `session/new`, `session/prompt`, and `session/cancel`.
//!
//! Never writes to stdout outside the ACP stdio transport; diagnostics go to stderr.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use agent_client_protocol::{Agent, Stdio, schema::ProtocolVersion, v1::schema};
use uuid::Uuid;

use crate::{
    bot::BotConfig,
    config,
    runtime::{
        RunManager, RuntimeContext, RuntimeEventKind, SubmitOutcome, SubmitRequest, Trigger,
    },
    store::BotStore,
};

const USAGE: &str = "Usage: vali acp [--bot <SLUG|NAME|UUID>] [--data-root <PATH>]\n\nRuns an ACP agent server on stdin/stdout backed by a Vali bot.\nIf --bot is omitted, a session selects by _meta.bot, matching workspace cwd, or the single configured bot.";

struct SessionState {
    bot: BotConfig,
    active: bool,
    run_id: Option<Uuid>,
    cancel_requested: bool,
}

/// Entry point for `vali acp ...`.
pub async fn run<I, S>(args: I) -> anyhow::Result<()>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = args.into_iter().map(Into::into);
    let mut bot_selector: Option<String> = None;
    let mut data_root: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                eprintln!("{USAGE}");
                return Ok(());
            }
            "--bot" => bot_selector = Some(next(&mut args, "--bot")?),
            "--data-root" => data_root = Some(PathBuf::from(next(&mut args, "--data-root")?)),
            other => anyhow::bail!("unknown argument {other}\n{USAGE}"),
        }
    }

    let root = data_root.unwrap_or_else(config::data_root);
    let store = Arc::new(BotStore::open(&root)?);
    let settings = store.settings()?;
    let context = RuntimeContext::default();
    let runtimes = crate::runtime::build_runtimes(&context, &store, &settings);
    let manager = RunManager::new(store.clone(), settings, runtimes, context).await?;

    serve_with_manager(store, manager, bot_selector, Stdio::new()).await
}

/// Run the ACP agent server over any `ConnectTo<Agent>` transport.
pub async fn serve_with_manager(
    store: Arc<BotStore>,
    manager: Arc<RunManager>,
    bot_selector: Option<String>,
    transport: impl agent_client_protocol::ConnectTo<Agent> + 'static,
) -> anyhow::Result<()> {
    let sessions: Arc<Mutex<BTreeMap<String, Arc<Mutex<SessionState>>>>> =
        Arc::new(Mutex::new(BTreeMap::new()));

    let sessions_new = sessions.clone();
    let store_new = store.clone();

    let sessions_prompt = sessions.clone();
    let store_prompt = store.clone();
    let manager_prompt = manager.clone();

    Agent
        .v1()
        .name("vali")
        .on_receive_request(
            async move |_req: schema::InitializeRequest, responder, _cx| {
                let response = schema::InitializeResponse::new(ProtocolVersion::V1);
                responder.respond(response)?;
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: schema::NewSessionRequest, responder, _cx| {
                let meta_bot = req
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("bot"))
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
                let selector = bot_selector
                    .clone()
                    .or(meta_bot)
                    .or_else(|| cwd_bot_selector(&store_new, &req.cwd));
                match resolve_bot(&store_new, selector.as_deref(), &req.cwd) {
                    Ok(bot) => match bot.validate() {
                        Ok(()) => {
                            let session_id = Uuid::new_v4().to_string();
                            let entry = Arc::new(Mutex::new(SessionState {
                                bot,
                                active: false,
                                run_id: None,
                                cancel_requested: false,
                            }));
                            if let Ok(mut map) = sessions_new.lock() {
                                map.insert(session_id.clone(), entry);
                            }
                            let _ = responder.respond(schema::NewSessionResponse::new(session_id));
                        }
                        Err(error) => {
                            let _ = responder.respond_with_internal_error(format!(
                                "Vali bot config is invalid: {error}"
                            ));
                        }
                    },
                    Err(error) => {
                        let _ = responder.respond_with_internal_error(error);
                    }
                }
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: schema::PromptRequest, responder, cx| {
                let prompt_text = forseti::acp::prompt_blocks_to_text(&req.prompt);
                if prompt_text.trim().is_empty() {
                    let _ = responder.respond_with_internal_error("prompt text must not be empty");
                    return Ok(());
                }
                let entry = sessions_prompt
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&req.session_id.to_string()).cloned());
                let Some(entry) = entry else {
                    let _ = responder.respond_with_internal_error("unknown ACP session");
                    return Ok(());
                };

                let (bot, trigger) = {
                    let Ok(mut state) = entry.lock() else {
                        let _ = responder.respond_with_internal_error("session lock poisoned");
                        return Ok(());
                    };
                    if state.active {
                        let _ = responder.respond_with_internal_error(
                            "session already has an active prompt turn",
                        );
                        return Ok(());
                    }
                    let trigger = Trigger::Acp(req.session_id.to_string());
                    state.active = true;
                    state.cancel_requested = false;
                    (state.bot.clone(), trigger)
                };

                let submit = manager_prompt.submit(SubmitRequest {
                    bot: bot.clone(),
                    trigger,
                    prompt: prompt_text,
                    automation_id: None,
                });
                let run_id = match submit {
                    Ok(SubmitOutcome::Started(record) | SubmitOutcome::Queued(record)) => record.id,
                    Ok(SubmitOutcome::SkippedBusy(_)) => {
                        if let Ok(mut state) = entry.lock() {
                            state.active = false;
                        }
                        let _ = responder
                            .respond_with_internal_error("Vali bot skipped busy schedule slot");
                        return Ok(());
                    }
                    Err(error) => {
                        if let Ok(mut state) = entry.lock() {
                            state.active = false;
                        }
                        let _ = responder.respond_with_internal_error(error.to_string());
                        return Ok(());
                    }
                };
                if let Ok(mut state) = entry.lock() {
                    state.run_id = Some(run_id);
                }

                let session_id = req.session_id.clone();
                let store = store_prompt.clone();
                let manager = manager_prompt.clone();
                tokio::spawn(async move {
                    let outcome =
                        run_prompt_turn(&store, &manager, &bot, run_id, &session_id, &cx, &entry)
                            .await;
                    if let Ok(mut state) = entry.lock() {
                        state.active = false;
                        state.run_id = None;
                    }
                    match outcome {
                        Ok(stop_reason) => {
                            let _ = responder.respond(schema::PromptResponse::new(stop_reason));
                        }
                        Err(message) => {
                            let _ = responder.respond_with_internal_error(message);
                        }
                    }
                });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notif: schema::CancelNotification, _cx| {
                let entry = sessions
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&notif.session_id.to_string()).cloned());
                if let Some(entry) = entry
                    && let Ok(mut state) = entry.lock()
                {
                    state.cancel_requested = true;
                    if let Some(run_id) = state.run_id {
                        manager.cancel_run(run_id);
                    }
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(transport)
        .await
        .map_err(|error| anyhow::anyhow!("ACP server failed: {error}"))
}

async fn run_prompt_turn(
    store: &Arc<BotStore>,
    manager: &Arc<RunManager>,
    bot: &BotConfig,
    run_id: Uuid,
    session_id: &schema::SessionId,
    cx: &agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
    entry: &Arc<Mutex<SessionState>>,
) -> Result<schema::StopReason, String> {
    let started = Instant::now();
    let max_duration = Duration::from_secs(1800);
    let mut cursor = 0usize;
    let mut tool_ids: HashMap<String, VecDeque<String>> = HashMap::new();
    let mut tool_seq = 0usize;
    let mut streamed_message = false;
    let mut cancel_sent = false;

    loop {
        let cancelled = entry
            .lock()
            .ok()
            .map(|state| state.cancel_requested)
            .unwrap_or(false);
        if cancelled && !cancel_sent {
            manager.cancel_run(run_id);
            cancel_sent = true;
        }
        if started.elapsed() > max_duration && !cancel_sent {
            manager.cancel_run(run_id);
            cancel_sent = true;
        }

        drain_run_events(
            store,
            bot,
            run_id,
            session_id,
            cx,
            &mut cursor,
            &mut tool_ids,
            &mut tool_seq,
            &mut streamed_message,
        );

        let record = store
            .load_run(&bot.slug, run_id)
            .map_err(|error| error.to_string())?;
        if let Some(record) = record {
            let status = record.status;
            let terminal = matches!(
                status,
                crate::runtime::RunStatus::Completed
                    | crate::runtime::RunStatus::Failed
                    | crate::runtime::RunStatus::Cancelled
                    | crate::runtime::RunStatus::Interrupted
                    | crate::runtime::RunStatus::SkippedBusy
            ) || (status == crate::runtime::RunStatus::NeedsYou
                && record.refusal_reason.is_some());

            if terminal {
                // One last drain after run record write to flush trailing events.
                drain_run_events(
                    store,
                    bot,
                    run_id,
                    session_id,
                    cx,
                    &mut cursor,
                    &mut tool_ids,
                    &mut tool_seq,
                    &mut streamed_message,
                );
                if cancelled || status == crate::runtime::RunStatus::Cancelled {
                    return Ok(schema::StopReason::Cancelled);
                }
                return match status {
                    crate::runtime::RunStatus::Completed => {
                        if !streamed_message && !record.answer.trim().is_empty() {
                            send_text_chunk(session_id, cx, &record.answer)?;
                        }
                        Ok(schema::StopReason::EndTurn)
                    }
                    crate::runtime::RunStatus::NeedsYou => {
                        let reason = record
                            .refusal_reason
                            .unwrap_or_else(|| "Vali bot needs input".to_owned());
                        if !streamed_message {
                            send_text_chunk(session_id, cx, &reason)?;
                        }
                        Ok(schema::StopReason::Refusal)
                    }
                    _ => Err(record
                        .error
                        .unwrap_or_else(|| format!("Vali bot run ended with {}", status.label()))),
                };
            }
        }

        if cancel_sent && started.elapsed() > Duration::from_secs(30) {
            // Cancellation requested but underlying process still winding down:
            // respond Cancelled immediately per ACP cancellation contract.
            return Ok(schema::StopReason::Cancelled);
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_run_events(
    store: &Arc<BotStore>,
    bot: &BotConfig,
    run_id: Uuid,
    session_id: &schema::SessionId,
    cx: &agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
    cursor: &mut usize,
    tool_ids: &mut HashMap<String, VecDeque<String>>,
    tool_seq: &mut usize,
    streamed_message: &mut bool,
) {
    let Ok(events) = store.read_events(&bot.slug, run_id) else {
        return;
    };
    if *cursor >= events.len() {
        *cursor = events.len();
        return;
    }
    for event in &events[*cursor..] {
        match &event.kind {
            RuntimeEventKind::AssistantMessage { text } if !text.trim().is_empty() => {
                let _ = send_text_chunk(session_id, cx, text);
                *streamed_message = true;
            }
            RuntimeEventKind::ToolStarted { name, .. } => {
                *tool_seq += 1;
                let id = format!("{run_id}-{}", *tool_seq);
                tool_ids
                    .entry(name.clone())
                    .or_default()
                    .push_back(id.clone());
                let call = schema::ToolCall::new(id, name.clone())
                    .status(schema::ToolCallStatus::InProgress);
                let _ = cx.send_notification(schema::SessionNotification::new(
                    session_id.clone(),
                    schema::SessionUpdate::ToolCall(call),
                ));
            }
            RuntimeEventKind::ToolFinished { name, is_error, .. } => {
                let id = tool_ids
                    .get_mut(name)
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_else(|| format!("{run_id}-unknown"));
                let status = if *is_error {
                    schema::ToolCallStatus::Failed
                } else {
                    schema::ToolCallStatus::Completed
                };
                let update = schema::ToolCallUpdate::new(
                    id,
                    schema::ToolCallUpdateFields::new().status(status),
                );
                let _ = cx.send_notification(schema::SessionNotification::new(
                    session_id.clone(),
                    schema::SessionUpdate::ToolCallUpdate(update),
                ));
            }
            _ => {}
        }
    }
    *cursor = events.len();
}

fn send_text_chunk(
    session_id: &schema::SessionId,
    cx: &agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
    text: &str,
) -> Result<(), String> {
    cx.send_notification(schema::SessionNotification::new(
        session_id.clone(),
        schema::SessionUpdate::AgentMessageChunk(schema::ContentChunk::new(
            schema::ContentBlock::Text(schema::TextContent::new(text)),
        )),
    ))
    .map_err(|error| format!("failed to send ACP notification: {error}"))
}

fn cwd_bot_selector(store: &Arc<BotStore>, cwd: &Path) -> Option<String> {
    let entries = store.list_bots().ok()?;
    let matches: Vec<&BotConfig> = entries
        .iter()
        .filter_map(|entry| entry.config.as_ref())
        .filter(|bot| paths_match(&bot.workspace, cwd))
        .collect();
    if matches.len() == 1 {
        Some(matches[0].slug.clone())
    } else {
        None
    }
}

fn paths_match(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn resolve_bot(
    store: &Arc<BotStore>,
    selector: Option<&str>,
    cwd: &Path,
) -> Result<BotConfig, String> {
    let entries = store.list_bots().map_err(|error| error.to_string())?;
    let bots: Vec<BotConfig> = entries
        .into_iter()
        .filter_map(|entry| entry.config)
        .collect();
    let available = bots
        .iter()
        .map(|bot| bot.slug.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if bots.is_empty() {
        return Err("no Vali bots are configured in this data root".to_owned());
    }
    if let Some(selector) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        return bots
            .into_iter()
            .find(|bot| {
                bot.slug.eq_ignore_ascii_case(selector)
                    || bot.name.eq_ignore_ascii_case(selector)
                    || bot.id.to_string() == selector
            })
            .ok_or_else(|| {
                format!(
                    "no Vali bot matches '{selector}' (available: {})",
                    available
                )
            });
    }
    let cwd_matches: Vec<BotConfig> = bots
        .iter()
        .filter(|bot| paths_match(&bot.workspace, cwd))
        .cloned()
        .collect();
    if cwd_matches.len() == 1 {
        return Ok(cwd_matches.into_iter().next().unwrap());
    }
    if bots.len() == 1 {
        return Ok(bots.into_iter().next().unwrap());
    }
    Err(format!(
        "multiple Vali bots exist; pass --bot <slug> or set session _meta.bot (available: {})",
        available
    ))
}

fn next<I: Iterator<Item = String>>(args: &mut I, flag: &str) -> anyhow::Result<String> {
    args.next()
        .ok_or_else(|| anyhow::anyhow!("missing value for {flag}\n{USAGE}"))
}
