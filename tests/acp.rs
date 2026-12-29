//! End-to-end ACP interoperability tests for Vali:
//! - `vali acp` stdio server driven by Forseti's ACP client (`run_acp_prompt` and `agent::execute`).
//! - Vali `RuntimeKind::Acp` (`AcpRuntime`) executing an external ACP server (`vali acp`) and cancelling.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::sync::{mpsc, watch};

use forseti::{
    acp::run_acp_prompt,
    agent::{AgentRequest, execute},
    dispatch::{ToolDispatcher, ToolInvocation},
    model::{AcpConfig, AgentDefinition, RunId, Value},
    run::ReceivedValue,
    tool::CommandResult,
};
use vali::{
    acp,
    bot::{BotConfig, CustomCommand, PermissionMode, RuntimeConfig, RuntimeKind, WebhookConfig},
    runtime::acp::AcpRuntime,
    runtime::{AgentRuntime, RunRequest, RuntimeContext, RuntimeEventKind},
    store::BotStore,
};

const VALI_BIN: &str = env!("CARGO_BIN_EXE_vali");

fn make_bot(
    name: &str,
    slug: &str,
    kind: RuntimeKind,
    perm: PermissionMode,
    program: &str,
    args: Vec<String>,
    workspace: &Path,
) -> BotConfig {
    BotConfig {
        version: 1,
        id: uuid::Uuid::new_v4(),
        name: name.into(),
        slug: slug.into(),
        workspace: workspace.to_path_buf(),
        runtime: RuntimeConfig {
            kind,
            model: None,
            permission: perm,
            custom: Some(CustomCommand {
                program: PathBuf::from(program),
                args,
            }),
            forseti: None,
            mcp_servers: Vec::new(),
        },
        automations: Vec::new(),
        schedules_paused: false,
        webhooks: WebhookConfig::default(),
    }
}

fn create_custom_echo_bot(store: &BotStore, slug: &str, workspace: &Path) -> BotConfig {
    let bot = make_bot(
        &format!("Echo{}", slug.replace('-', "")),
        slug,
        RuntimeKind::Custom,
        PermissionMode::ReadOnly,
        "/bin/sh",
        vec!["-c".into(), format!("printf 'bot-{slug}-reply:'; cat")],
        workspace,
    );
    store
        .create(bot, "You are an ACP test bot.")
        .expect("create bot")
}

#[derive(Debug)]
struct UnusedDispatcher;

impl ToolDispatcher for UnusedDispatcher {
    fn dispatch(
        &self,
        _invocation: ToolInvocation,
    ) -> futures::future::BoxFuture<'static, CommandResult> {
        Box::pin(async move {
            CommandResult {
                content: "unused".into(),
                is_error: true,
                duration: Duration::ZERO,
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vali_acp_server_driven_by_forseti_client_and_agent_execute() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("vali-data");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = BotStore::open(&root).expect("open BotStore");
    let bot = create_custom_echo_bot(&store, "helper", &workspace);

    // 1. Direct ACP client call against `vali acp` binary subprocess.
    let config = AcpConfig {
        command: VALI_BIN.to_owned(),
        args: vec![
            "acp".into(),
            "--bot".into(),
            bot.slug.clone(),
            "--data-root".into(),
            root.to_string_lossy().into_owned(),
        ],
        timeout_secs: 40,
        ..Default::default()
    };
    let outcome = run_acp_prompt(
        &config,
        &workspace,
        Vec::new(),
        None,
        vec![agent_client_protocol::v1::schema::ContentBlock::Text(
            agent_client_protocol::v1::schema::TextContent::new("hello from acp client"),
        )],
        None,
    )
    .await
    .expect("vali acp prompt succeeds");
    assert_eq!(
        outcome.stop_reason,
        agent_client_protocol::v1::schema::StopReason::EndTurn
    );
    assert!(
        outcome.text.contains("bot-helper-reply:")
            && outcome.text.contains("hello from acp client"),
        "unexpected Vali ACP reply: {:?}",
        outcome.text
    );

    // Vali persisted the completed run on behalf of its bot.
    let runs = store.list_runs(&bot.slug).expect("list runs");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, vali::runtime::RunStatus::Completed);

    // 2. A Forseti embedded AgentDefinition using ACP transport with Vali preset shape.
    let preset = AcpConfig::vali_bot(&bot.slug);
    assert_eq!(preset.args, vec!["acp", "--bot", &bot.slug]);
    let mut forseti_acp = AcpConfig::vali_bot(&bot.slug);
    forseti_acp.command = VALI_BIN.to_owned();
    forseti_acp.args = vec![
        "acp".into(),
        "--bot".into(),
        bot.slug.clone(),
        "--data-root".into(),
        root.to_string_lossy().into_owned(),
    ];
    forseti_acp.timeout_secs = 40;

    let agent_output = execute(AgentRequest {
        run_id: RunId(uuid::Uuid::new_v4()),
        node_id: None,
        task_id: None,
        agent_id: "vali-helper".into(),
        definition: AgentDefinition {
            agent_id: "vali-helper".into(),
            acp: Some(forseti_acp),
            ..Default::default()
        },
        run_working_dir: workspace.clone(),
        inputs: vec![ReceivedValue {
            value: Arc::new(Value::Text("hello from forseti agent".into())),
            source_title: "Start".into(),
        }],
        tools: Vec::new(),
        history: Vec::new(),
        dispatcher: Arc::new(UnusedDispatcher),
    })
    .await
    .expect("Forseti agent::execute over ACP to Vali succeeds");
    assert!(
        agent_output.text.contains("hello from forseti agent"),
        "unexpected reply: {:?}",
        agent_output.text
    );

    // 3. Unknown bot selector fails cleanly at session/new with an error (no hang).
    let bad_config = AcpConfig {
        args: vec![
            "acp".into(),
            "--bot".into(),
            "nonexistent-bot".into(),
            "--data-root".into(),
            root.to_string_lossy().into_owned(),
        ],
        ..config
    };
    let bad_result = run_acp_prompt(
        &bad_config,
        &workspace,
        Vec::new(),
        None,
        vec![agent_client_protocol::v1::schema::ContentBlock::Text(
            agent_client_protocol::v1::schema::TextContent::new("ping"),
        )],
        None,
    )
    .await;
    assert!(
        bad_result.is_err(),
        "unknown bot selector must error at session/new"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vali_acp_runtime_runs_external_acp_agent_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("vali-data");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = BotStore::open(&root).expect("open BotStore");
    let target = create_custom_echo_bot(&store, "target", &workspace);

    // A Vali bot configured with RuntimeKind::Acp pointing at `vali acp --bot target`.
    let caller = make_bot(
        "Caller",
        "caller",
        RuntimeKind::Acp,
        PermissionMode::Edit,
        VALI_BIN,
        vec![
            "acp".into(),
            "--bot".into(),
            target.slug.clone(),
            "--data-root".into(),
            root.to_string_lossy().into_owned(),
            "{prompt}".into(), // Custom placeholder must be stripped by AcpRuntime.
        ],
        &workspace,
    );
    caller.validate().expect("Acp bot config validates");

    let runtime = AcpRuntime::new(RuntimeContext {
        mcp_program: PathBuf::from(VALI_BIN),
    });
    runtime
        .validate(&caller)
        .await
        .expect("AcpRuntime validates");

    let run_id = uuid::Uuid::new_v4();
    let run_dir = dir.path().join("caller-runs").join(run_id.to_string());
    std::fs::create_dir_all(&run_dir).unwrap();
    let request = RunRequest {
        run_id,
        bot: caller.clone(),
        prompt: "ping through AcpRuntime".into(),
        session_key: "acp-test".into(),
        resume_id: None,
        run_dir,
        forseti: None,
    };
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let (_cancel_tx, cancel_rx) = watch::channel(false);

    let outcome = tokio::time::timeout(
        Duration::from_secs(40),
        runtime.execute(request, events_tx, cancel_rx),
    )
    .await
    .expect("AcpRuntime completes before timeout")
    .expect("AcpRuntime succeeds");

    assert!(
        outcome.answer.contains("bot-target-reply:")
            && outcome.answer.contains("ping through AcpRuntime"),
        "unexpected AcpRuntime answer: {:?}",
        outcome.answer
    );
    assert!(outcome.refusal.is_none());

    let mut saw_assistant = false;
    while let Ok(event) = events_rx.try_recv() {
        if matches!(event.kind, RuntimeEventKind::AssistantMessage { .. }) {
            saw_assistant = true;
        }
    }
    assert!(
        saw_assistant,
        "AcpRuntime emitted persisted AssistantMessage event"
    );

    // Unused acp::run symbol reference check via binary help subcommand path.
    let help = tokio::process::Command::new(VALI_BIN)
        .args(["acp", "--help"])
        .output()
        .await
        .expect("vali acp --help runs");
    assert!(help.status.success(), "vali acp --help exits zero");
    let _ = acp::run::<Vec<String>, String>;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vali_acp_runtime_cancels_active_turn_promptly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("vali-data");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = BotStore::open(&root).expect("open BotStore");
    let sleeper = store
        .create(
            make_bot(
                "Sleeper",
                "sleeper",
                RuntimeKind::Custom,
                PermissionMode::ReadOnly,
                "/bin/sh",
                vec!["-c".into(), "sleep 5".into()],
                &workspace,
            ),
            "soul",
        )
        .expect("create sleeper bot");

    let caller = make_bot(
        "CancelCaller",
        "cancel-caller",
        RuntimeKind::Acp,
        PermissionMode::Edit,
        VALI_BIN,
        vec![
            "acp".into(),
            "--bot".into(),
            sleeper.slug.clone(),
            "--data-root".into(),
            root.to_string_lossy().into_owned(),
        ],
        &workspace,
    );

    let runtime = AcpRuntime::new(RuntimeContext {
        mcp_program: PathBuf::from(VALI_BIN),
    });
    let run_id = uuid::Uuid::new_v4();
    let run_dir = dir.path().join("cancel-run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let request = RunRequest {
        run_id,
        bot: caller,
        prompt: "wait forever".into(),
        session_key: "acp-cancel".into(),
        resume_id: None,
        run_dir,
        forseti: None,
    };
    let (events_tx, _events_rx) = mpsc::channel(64);
    let (cancel_tx, cancel_rx) = watch::channel(false);

    let handle = tokio::spawn(async move { runtime.execute(request, events_tx, cancel_rx).await });
    tokio::time::sleep(Duration::from_millis(700)).await;
    cancel_tx.send(true).expect("send cancel");

    let result = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("cancelled AcpRuntime returns within 5s")
        .expect("task did not panic");
    assert!(result.is_ok(), "cancellation returns clean Ok outcome");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vali_acp_server_honors_wire_session_cancel() {
    use agent_client_protocol::{
        AcpAgent, AcpAgentConfig, Client, schema::ProtocolVersion, v1::schema,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("vali-data");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = BotStore::open(&root).expect("open BotStore");
    let sleeper = store
        .create(
            make_bot(
                "SleeperWire",
                "sleeper-wire",
                RuntimeKind::Custom,
                PermissionMode::ReadOnly,
                "/bin/sh",
                vec!["-c".into(), "sleep 10".into()],
                &workspace,
            ),
            "soul",
        )
        .expect("create sleeper bot");

    let transport = AcpAgent::new(AcpAgentConfig::new(VALI_BIN).args(vec![
        "acp".to_owned(),
        "--bot".to_owned(),
        sleeper.slug.clone(),
        "--data-root".to_owned(),
        root.to_string_lossy().into_owned(),
    ]));

    tokio::time::timeout(Duration::from_secs(20), async move {
        Client
            .v1()
            .name("cancel-test-client")
            .connect_with(transport, async |cx| {
                cx.send_request(schema::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(schema::NewSessionRequest::new(workspace.clone()))
                    .block_task()
                    .await?;
                let fut = cx
                    .send_request(schema::PromptRequest::new(
                        session.session_id.clone(),
                        vec![schema::ContentBlock::Text(schema::TextContent::new(
                            "sleep",
                        ))],
                    ))
                    .block_task();
                tokio::pin!(fut);
                tokio::time::sleep(Duration::from_millis(900)).await;
                cx.send_notification(schema::CancelNotification::new(session.session_id.clone()))?;
                let response = (&mut fut).await?;
                assert_eq!(
                    response.stop_reason,
                    schema::StopReason::Cancelled,
                    "server must respond with StopReason::Cancelled on session/cancel"
                );
                Ok(())
            })
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    })
    .await
    .expect("wire cancel completes promptly")
    .expect("client connection succeeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chained_acp_hop_forseti_client_to_vali_acp_bot_to_vali_target() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("vali-data");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = BotStore::open(&root).expect("open BotStore");
    let target = create_custom_echo_bot(&store, "inner-target", &workspace);

    // Middle bot uses RuntimeKind::Acp to talk to inner-target via ACP; its own data root
    // is a separate directory so RunManager instances do not share run state.
    let root2 = dir.path().join("vali-data-middle");
    let store2 = BotStore::open(&root2).expect("open middle BotStore");
    let middle = store2
        .create(
            make_bot(
                "MiddleRelay",
                "middle-relay",
                RuntimeKind::Acp,
                PermissionMode::Edit,
                VALI_BIN,
                vec![
                    "acp".into(),
                    "--bot".into(),
                    target.slug.clone(),
                    "--data-root".into(),
                    root.to_string_lossy().into_owned(),
                ],
                &workspace,
            ),
            "relay soul",
        )
        .expect("create middle bot");

    // External ACP client (Forseti) -> `vali acp --bot middle-relay` -> AcpRuntime
    // -> `vali acp --bot inner-target` -> Custom bot target.
    let outer = AcpConfig {
        command: VALI_BIN.to_owned(),
        args: vec![
            "acp".into(),
            "--bot".into(),
            middle.slug.clone(),
            "--data-root".into(),
            root2.to_string_lossy().into_owned(),
        ],
        timeout_secs: 45,
        ..Default::default()
    };
    let outcome = run_acp_prompt(
        &outer,
        &workspace,
        Vec::new(),
        None,
        vec![agent_client_protocol::v1::schema::ContentBlock::Text(
            agent_client_protocol::v1::schema::TextContent::new("hopped payload"),
        )],
        None,
    )
    .await
    .expect("chained ACP hop succeeds");
    assert!(
        outcome.text.contains("bot-inner-target-reply:") && outcome.text.contains("hopped payload"),
        "expected relayed reply through both hops, got {:?}",
        outcome.text
    );
    assert_eq!(store2.list_runs(&middle.slug).unwrap().len(), 1);
    assert_eq!(store.list_runs(&target.slug).unwrap().len(), 1);
}
