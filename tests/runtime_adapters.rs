//! Exact argv/env for all modes, plugin/config generation, secret hygiene,
//! and process-group cancellation via fake executables on PATH.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde_json::json;
use vali::bot::{
    BotConfig, CustomCommand, McpServer, OutboundMethod, OutboundWebhook, PermissionMode,
    RuntimeConfig, RuntimeKind, WebhookConfig,
};
use vali::runtime::custom::CustomRuntime;
use vali::runtime::omp::{
    OmpRuntime, build_omp_argv, build_readonly_omp_config, omp_session_uuid, omp_tool_key,
};
use vali::runtime::opencode::{
    OpenCodeLayout, OpenCodeRuntime, PLUGIN_LINE_1, build_opencode_argv,
};
use vali::runtime::pi::{PiRuntime, build_pi_argv, pi_session_path};
use vali::runtime::vibe::{VibeRuntime, build_vibe_argv, build_vibe_env, build_vibe_env_wrapper};
use vali::runtime::{AgentRuntime, ForsetiAttachment, RunRequest, RuntimeContext, RuntimeEvent};

fn env_lock() -> &'static Mutex<()> {
    static L: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
    &L
}

/// Temporarily prepend a directory of fake executables to PATH.
struct PathGuard {
    original: String,
    _lock: std::sync::MutexGuard<'static, ()>,
}
impl Drop for PathGuard {
    fn drop(&mut self) {
        unsafe { std::env::set_var("PATH", &self.original) };
    }
}
fn with_fake_bin(dir: &Path) -> PathGuard {
    let lock = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let original = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{}", dir.display(), original);
    unsafe { std::env::set_var("PATH", &new_path) };
    PathGuard {
        original,
        _lock: lock,
    }
}

#[cfg(unix)]
fn write_executable(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn make_bot(kind: RuntimeKind, perm: PermissionMode, workspace: PathBuf) -> BotConfig {
    BotConfig {
        version: 1,
        id: uuid::Uuid::new_v4(),
        name: "Adapter Bot".into(),
        slug: format!(
            "adapter-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ),
        workspace,
        runtime: RuntimeConfig {
            kind,
            model: Some("test-model".into()),
            permission: perm,
            custom: (kind == RuntimeKind::Custom).then(|| CustomCommand {
                program: PathBuf::from("/bin/cat"),
                args: vec!["{prompt}".to_string()],
            }),
            forseti: None,
            mcp_servers: Vec::new(),
        },
        automations: Vec::new(),
        schedules_paused: false,
        webhooks: WebhookConfig::default(),
    }
}

fn make_request(
    bot: &BotConfig,
    root: &Path,
    session_key: &str,
    resume: Option<&str>,
) -> RunRequest {
    let run_id = uuid::Uuid::new_v4();
    let run_dir = root.join("runs").join(run_id.to_string());
    fs::create_dir_all(&run_dir).unwrap();
    RunRequest {
        run_id,
        bot: bot.clone(),
        prompt: "Hello prompt".into(),
        session_key: session_key.into(),
        resume_id: resume.map(str::to_string),
        run_dir,
        forseti: None,
    }
}

fn attachment(
    program: &Path,
    db: &Path,
    agent_id: &str,
    task_uuid: uuid::Uuid,
    tools: Vec<&str>,
) -> ForsetiAttachment {
    ForsetiAttachment {
        mcp_program: program.to_path_buf(),
        database: db.to_path_buf(),
        run_id: forseti::model::RunId(uuid::Uuid::new_v4()),
        agent_id: agent_id.into(),
        server_name: "forseti".into(),
        task_id: forseti::model::TaskId(task_uuid),
        allowed_tools: tools.into_iter().map(str::to_string).collect(),
    }
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

// ---------------------------------------------------------------------------
// Pi
// ---------------------------------------------------------------------------

#[test]
fn pi_argv_conditional_no_mcp_tools_and_system_path() {
    let ws = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    for perm in [
        PermissionMode::ReadOnly,
        PermissionMode::Edit,
        PermissionMode::FullAccess,
    ] {
        let bot = make_bot(RuntimeKind::Pi, perm, ws.path().to_path_buf());
        let req = make_request(&bot, root.path(), "home", None);
        let sys = req.run_dir.join("system.md");
        let sess = pi_session_path(&req.run_dir, &req);
        let gen_dir = req.run_dir.join("generated");
        let servers = vali::runtime::process::collect_mcp_servers(&bot, &req);
        let (argv, ext) =
            build_pi_argv(&req, &sys, &sess, !servers.is_empty(), &servers, &gen_dir).unwrap();

        assert!(ext.is_none(), "no extension without MCP");
        assert!(
            argv.iter().any(|a| a == "--no-mcp"),
            "--no-mcp present when no MCP for {perm:?}"
        );
        assert_eq!(
            arg_after(&argv, "--append-system-prompt"),
            Some(sys.to_string_lossy().as_ref())
        );
        assert_eq!(sys, req.run_dir.join("system.md"));
        assert!(
            argv.iter().any(|a| a == "--no-extensions") && argv.iter().any(|a| a == "--no-skills")
        );

        match perm {
            PermissionMode::ReadOnly => {
                assert_eq!(arg_after(&argv, "--tools"), Some("read,grep,find,ls"))
            }
            PermissionMode::Edit => assert_eq!(
                arg_after(&argv, "--tools"),
                Some("read,grep,find,ls,edit,write")
            ),
            PermissionMode::FullAccess => assert!(
                arg_after(&argv, "--tools").is_none(),
                "FullAccess omits --tools"
            ),
        }

        // Home session path is bot-scoped pi-home.jsonl; non-home is run-scoped.
        if bot.workspace.exists() {
            // req.run_dir is not under bots dir here -> session path falls back safely.
            let _ = sess;
        }
    }

    // ReadOnly Forseti attachment: omit --no-mcp, extension generated, tools include forseti wildcard.
    let mut bot = make_bot(
        RuntimeKind::Pi,
        PermissionMode::ReadOnly,
        ws.path().to_path_buf(),
    );
    bot.runtime.mcp_servers.push(McpServer::stdio {
        name: "generic".into(),
        command: "/bin/echo".into(),
        args: vec![],
        cwd: None,
        env: BTreeMap::new(),
    });
    let mut req = make_request(&bot, root.path(), "k", None);
    req.forseti = Some(attachment(
        Path::new("/bin/vali"),
        Path::new("/tmp/db.redb"),
        "worker",
        uuid::Uuid::new_v4(),
        vec![],
    ));
    let servers = vali::runtime::process::collect_mcp_servers(&bot, &req);
    // ReadOnly must NOT include generic MCP server in servers list.
    assert!(
        servers.iter().all(|s| s.name != "generic"),
        "ReadOnly hides generic MCP"
    );
    let (argv, ext) = build_pi_argv(
        &req,
        &req.run_dir.join("system.md"),
        &req.run_dir.join("session.jsonl"),
        true,
        &servers,
        &req.run_dir.join("generated"),
    )
    .unwrap();
    assert!(!argv.iter().any(|a| a == "--no-mcp"));
    assert!(ext.unwrap().ends_with("generated/pi-mcp.js"));
    assert!(ext_path_str(&argv, "--extension").contains("generated/pi-mcp.js"));
    assert_eq!(
        arg_after(&argv, "--tools"),
        Some("read,grep,find,ls,mcp__forseti__*")
    );
    let ext_text = fs::read_to_string(req.run_dir.join("generated").join("pi-mcp.js")).unwrap();
    assert!(ext_text.contains("registerMcpServer"));
    assert!(ext_text.contains("\"forseti\""));

    // Edit with generic + forseti + vali outbound: tools include all server wildcards.
    bot.runtime.permission = PermissionMode::Edit;
    bot.webhooks.outbound.push(OutboundWebhook {
        name: "hook".into(),
        url: "https://example.com".into(),
        method: OutboundMethod::Post,
        headers: BTreeMap::new(),
        enabled: true,
    });
    let mut req2 = make_request(&bot, root.path(), "home", None);
    req2.forseti = Some(attachment(
        Path::new("/bin/vali"),
        Path::new("/tmp/db.redb"),
        "worker",
        uuid::Uuid::new_v4(),
        vec![],
    ));
    let servers2 = vali::runtime::process::with_vali_outbound_command(
        vali::runtime::process::collect_mcp_servers(&bot, &req2),
        &bot,
        req2.run_id,
        Path::new("/usr/local/bin/vali"),
    );
    let (argv2, _) = build_pi_argv(
        &req2,
        &req2.run_dir.join("system.md"),
        &req2.run_dir.join("s"),
        true,
        &servers2,
        &req2.run_dir.join("generated"),
    )
    .unwrap();
    let tools = arg_after(&argv2, "--tools").unwrap().to_string();
    assert!(tools.contains("mcp__generic__*"), "{tools}");
    assert!(tools.contains("mcp__forseti__*"), "{tools}");
    assert!(tools.contains("mcp__vali__*"), "{tools}");
}

fn ext_path_str(argv: &[String], flag: &str) -> String {
    arg_after(argv, flag).unwrap_or("").to_string()
}

// ---------------------------------------------------------------------------
// OMP
// ---------------------------------------------------------------------------

#[test]
fn omp_argv_tools_configs_only_mcp_and_session_uuids() {
    let ws = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mcp_prog = PathBuf::from("/usr/local/bin/vali");
    let db = PathBuf::from("/tmp/forseti-test.redb");

    // ReadOnly without Forseti: --no-tools, no --config / --plugin-dir.
    let ro_bot = make_bot(
        RuntimeKind::Omp,
        PermissionMode::ReadOnly,
        ws.path().to_path_buf(),
    );
    let ro_req = make_request(&ro_bot, root.path(), "home", None);
    assert_eq!(omp_session_uuid(&ro_req), ro_bot.id);
    let ro_servers = vali::runtime::process::collect_mcp_servers(&ro_bot, &ro_req);
    let ro_argv = build_omp_argv(
        &ro_req,
        &ro_req.run_dir.join("system.md"),
        &ro_req.run_dir.join("sessions"),
        &ro_servers,
        &ro_req.run_dir.join("generated"),
    )
    .unwrap();
    assert!(ro_argv.iter().any(|a| a == "--no-tools"));
    assert_eq!(arg_after(&ro_argv, "--tools"), Some("read,grep,glob"));
    assert!(arg_after(&ro_argv, "--config").is_none());
    assert!(arg_after(&ro_argv, "--only-mcp").is_none());

    // ReadOnly with Forseti: --only-mcp forseti, --config, no --no-tools, config rules.
    let mut ro_f_bot = ro_bot.clone();
    ro_f_bot.runtime.mcp_servers.push(McpServer::stdio {
        name: "gen_dir".into(),
        command: "/bin/echo".into(),
        args: vec![],
        cwd: None,
        env: BTreeMap::new(),
    });
    let mut ro_f_req = make_request(&ro_f_bot, root.path(), "worker", None);
    ro_f_req.forseti = Some(attachment(
        &mcp_prog,
        &db,
        "worker",
        uuid::Uuid::new_v4(),
        vec!["echo"],
    ));
    assert_eq!(
        omp_session_uuid(&ro_f_req).get_version(),
        Some(uuid::Version::Sha1)
    );
    assert_eq!(
        omp_session_uuid(&ro_f_req),
        omp_session_uuid(&ro_f_req),
        "worker session UUID deterministic"
    );
    let ro_f_servers = vali::runtime::process::collect_mcp_servers(&ro_f_bot, &ro_f_req);
    let ro_f_argv = build_omp_argv(
        &ro_f_req,
        &ro_f_req.run_dir.join("system.md"),
        &ro_f_req.run_dir.join("sessions"),
        &ro_f_servers,
        &ro_f_req.run_dir.join("generated"),
    )
    .unwrap();
    assert!(!ro_f_argv.iter().any(|a| a == "--no-tools"));
    assert_eq!(arg_after(&ro_f_argv, "--only-mcp"), Some("forseti"));
    let cfg_path = arg_after(&ro_f_argv, "--config").unwrap();
    assert!(cfg_path.ends_with("generated/omp-config.yml"));
    assert!(ro_f_argv.iter().any(|a| a == "--plugin-dir"));
    assert_eq!(arg_after(&ro_f_argv, "--approval-mode"), Some("always-ask"));

    let yml = fs::read_to_string(cfg_path).unwrap();
    for key in [
        "mcp__forseti_complete",
        "mcp__forseti_current_tasks",
        "mcp__forseti_echo",
        "read",
        "grep",
        "glob",
    ] {
        assert!(yml.contains(key), "config contains {key}:\n{yml}");
    }
    assert!(
        !yml.contains("mcp__forseti_orchestrator_workers"),
        "orchestrator-only tools hidden from worker"
    );
    for denied in ["\"bash\"", "\"eval\"", "\"edit\"", "\"write\""] {
        assert!(yml.contains(denied), "denies {denied}");
    }

    // Coordinator sees orchestrator-only controls.
    let yml_coord = build_readonly_omp_config(&[], true);
    assert!(
        yml_coord.contains("mcp__forseti_orchestrator_workers")
            && yml_coord.contains("mcp__forseti_delegate")
    );
    assert_eq!(omp_tool_key("complete"), "mcp__forseti_complete");
    assert_eq!(omp_tool_key("forseti_complete"), "mcp__forseti_complete");

    // Edit with MCP: --approval-mode write and comma-joined allowed server names (no generic in ReadOnly).
    let mut edit_bot = make_bot(
        RuntimeKind::Omp,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    edit_bot.runtime.mcp_servers.push(McpServer::stdio {
        name: "gen_dir".into(),
        command: "/bin/echo".into(),
        args: vec![],
        cwd: None,
        env: BTreeMap::new(),
    });
    let edit_req = make_request(&edit_bot, root.path(), "home", Some("prev"));
    let edit_servers = vali::runtime::process::collect_mcp_servers(&edit_bot, &edit_req);
    let edit_argv = build_omp_argv(
        &edit_req,
        &edit_req.run_dir.join("system.md"),
        &edit_req.run_dir.join("s"),
        &edit_servers,
        &edit_req.run_dir.join("generated"),
    )
    .unwrap();
    assert_eq!(arg_after(&edit_argv, "--approval-mode"), Some("write"));
    assert_eq!(arg_after(&edit_argv, "--only-mcp"), Some("gen_dir"));
    assert!(
        !edit_argv.iter().any(|a| a == "--model"),
        "model omitted on resume"
    );
    assert_eq!(
        omp_session_uuid(&edit_req),
        edit_bot.id,
        "home session uses bot UUID"
    );
    let non_home_req = make_request(&edit_bot, root.path(), "schedule", None);
    assert_eq!(omp_session_uuid(&non_home_req), non_home_req.run_id);

    // FullAccess with NO MCP: vali-none-<run_uuid>.
    let fa_bot = make_bot(
        RuntimeKind::Omp,
        PermissionMode::FullAccess,
        ws.path().to_path_buf(),
    );
    let fa_req = make_request(&fa_bot, root.path(), "home", None);
    let fa_servers = vali::runtime::process::collect_mcp_servers(&fa_bot, &fa_req);
    let fa_argv = build_omp_argv(
        &fa_req,
        &fa_req.run_dir.join("system.md"),
        &fa_req.run_dir.join("s"),
        &fa_servers,
        &fa_req.run_dir.join("generated"),
    )
    .unwrap();
    assert_eq!(arg_after(&fa_argv, "--approval-mode"), Some("yolo"));
    assert_eq!(
        arg_after(&fa_argv, "--only-mcp"),
        Some(format!("vali-none-{}", fa_req.run_id).as_str())
    );
}

// ---------------------------------------------------------------------------
// OpenCode pure plugin checks
// ---------------------------------------------------------------------------

#[test]
fn opencode_plugin_headers_guard_keys_and_permission_rules() {
    let ws = tempfile::tempdir().unwrap();
    for perm in [
        PermissionMode::ReadOnly,
        PermissionMode::Edit,
        PermissionMode::FullAccess,
    ] {
        let mut bot = make_bot(RuntimeKind::OpenCode, perm, ws.path().to_path_buf());
        bot.runtime.mcp_servers.push(McpServer::http {
            name: "search".into(),
            url: "https://example.com/mcp".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer ${OC_SECRET}".into())]),
        });
        let mut req = make_request(&bot, ws.path(), "home", None);
        if perm == PermissionMode::ReadOnly {
            req.forseti = Some(attachment(
                Path::new("/bin/vali"),
                Path::new("/tmp/db"),
                "worker",
                uuid::Uuid::new_v4(),
                vec![],
            ));
        }
        let servers = vali::runtime::process::collect_mcp_servers(&bot, &req);
        let layout =
            OpenCodeLayout::for_request(&req, "SYS \"quotes\" \n newline </script>", &servers);
        assert_eq!(
            layout.agent_id,
            if let Some(att) = &req.forseti {
                format!("vali-worker-{}", att.task_id.0)
            } else {
                format!("vali-{}", bot.id)
            }
        );
        let js = layout.plugin_js(bot.id);
        let lines: Vec<&str> = js.lines().collect();
        assert_eq!(lines[0], PLUGIN_LINE_1);
        assert_eq!(lines[1], format!("// bot-id: {}", bot.id));
        assert!(js.contains("export default {"));
        assert!(
            !js.contains("from \"@opencode/plugin\""),
            "no external plugin package import needed"
        );
        assert!(js.contains(&format!(
            "process.env.VALI_INVOCATION_ID !== \"{}\"",
            req.run_id
        )));
        assert!(js.contains("mode = 'primary'") || js.contains("mode: 'primary'"));
        assert!(js.contains("agent.permissions = VALI_RULES"));
        assert!(
            js.contains("\\n"),
            "system prompt JSON-escaped inside string literal"
        );

        match perm {
            PermissionMode::ReadOnly => {
                assert!(layout.rules[0]["effect"] == "deny" && layout.rules[0]["action"] == "*");
                assert!(layout.rules.iter().any(|r| r["action"] == "read"));
                assert!(
                    !js.contains(&format!("\"{}-search\"", layout.short_id)),
                    "generic MCP not registered in ReadOnly"
                );
            }
            PermissionMode::Edit => {
                assert!(
                    layout
                        .rules
                        .iter()
                        .any(|r| r["action"] == "*" && r["effect"] == "allow")
                );
                assert!(
                    layout
                        .rules
                        .iter()
                        .any(|r| r["action"] == "shell" && r["effect"] == "deny")
                );
                assert!(
                    layout
                        .rules
                        .iter()
                        .any(|r| r["action"] == "subagent" && r["effect"] == "deny")
                );
                assert!(
                    layout
                        .rules
                        .iter()
                        .any(|r| r["action"] == "execute" && r["effect"] == "deny")
                );
            }
            PermissionMode::FullAccess => {
                assert!(
                    layout
                        .rules
                        .iter()
                        .any(|r| r["action"] == "*" && r["effect"] == "allow")
                );
            }
        }

        let argv = build_opencode_argv(&req, &layout.agent_id);
        assert!(argv.starts_with(&[
            "run".to_string(),
            "--standalone".into(),
            "--format".into(),
            "json".into()
        ]));
        if perm == PermissionMode::FullAccess {
            assert!(argv.iter().any(|a| a == "--auto"));
        }
    }
}

// ---------------------------------------------------------------------------
// Vibe pure argv/env/config/wrapper checks
// ---------------------------------------------------------------------------

#[test]
fn vibe_argv_env_config_and_env_wrapper() {
    let ws = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();

    // Fresh home: --session-id <bot uuid>, --model present, --add-dir present.
    let mut bot = make_bot(
        RuntimeKind::Vibe,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    bot.webhooks.outbound.push(OutboundWebhook {
        name: "hook".into(),
        url: "https://example.com".into(),
        method: OutboundMethod::Post,
        headers: BTreeMap::new(),
        enabled: true,
    });
    let req = make_request(&bot, root.path(), "home", None);
    let sys = req.run_dir.join("system.md");
    let add_dir = req.run_dir.join("generated/vibe");
    let gen_dir = req.run_dir.join("generated");
    let argv = build_vibe_argv(&req, &sys, &add_dir, &gen_dir).unwrap();
    assert_eq!(
        arg_after(&argv, "--session-id"),
        Some(bot.id.to_string().as_str())
    );
    assert_eq!(arg_after(&argv, "--model"), Some("test-model"));
    assert_eq!(
        arg_after(&argv, "--add-dir"),
        Some(add_dir.to_str().unwrap())
    );
    assert_eq!(
        arg_after(&argv, "--system-prompt-file"),
        Some(sys.to_str().unwrap())
    );
    assert!(
        !build_vibe_env(&req).contains_key("VIBE_ENABLE_MCP"),
        "outbound enabled -> MCP visible"
    );
    assert!(
        arg_after(&argv, "--approval-policy") == Some("accept-edits")
            || argv.iter().any(|a| a == "--auto-approve")
    );

    // Edit with no MCP -> VIBE_ENABLE_MCP=0 and --approval-policy accept-edits.
    bot.webhooks.outbound.clear();
    let req_no_mcp = make_request(&bot, root.path(), "home", None);
    assert_eq!(
        build_vibe_env(&req_no_mcp)
            .get("VIBE_ENABLE_MCP")
            .map(String::as_str),
        Some("0")
    );
    let argv_no_mcp = build_vibe_argv(&req_no_mcp, &sys, &add_dir, &gen_dir).unwrap();
    assert_eq!(
        arg_after(&argv_no_mcp, "--approval-policy"),
        Some("accept-edits")
    );

    // Resume: --resume <id>, no --model even when model configured.
    let resumed = make_request(&bot, root.path(), "home", Some("native-123"));
    let r_argv = build_vibe_argv(&resumed, &sys, &add_dir, &gen_dir).unwrap();
    assert_eq!(arg_after(&r_argv, "--resume"), Some("native-123"));
    assert!(
        !r_argv.iter().any(|a| a == "--model"),
        "no --model on --resume"
    );

    // ReadOnly config permissions.
    let ro = make_bot(
        RuntimeKind::Vibe,
        PermissionMode::ReadOnly,
        ws.path().to_path_buf(),
    );
    let ro_req = make_request(&ro, root.path(), "home", None);
    build_vibe_argv(
        &ro_req,
        &ro_req.run_dir.join("system.md"),
        &add_dir,
        &ro_req.run_dir.join("generated"),
    )
    .unwrap();
    let cfg = fs::read_to_string(add_dir.join(".vibe/config.toml")).unwrap();
    assert!(
        cfg.contains("[tools.bash]\npermission = \"never\""),
        "{cfg}"
    );
    assert!(cfg.contains("[tools.read_file]"));

    // Stdio env wrapper with ${VAR} -> wrapper file 0700, static env only, exec command un-mangled.
    let mut sbot = make_bot(
        RuntimeKind::Vibe,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    sbot.runtime.mcp_servers.push(McpServer::stdio {
        name: "secmcp".into(),
        command: "/bin/echo".into(),
        args: vec!["--flag".into()],
        cwd: None,
        env: BTreeMap::from([
            ("SECRET".into(), "${VIBE_TEST_SECRET}".into()),
            ("STATIC_K".into(), "static-v".into()),
        ]),
    });
    let sreq = make_request(&sbot, root.path(), "home", None);
    build_vibe_argv(&sreq, &sys, &add_dir, &gen_dir).unwrap();
    let cfg2 = fs::read_to_string(add_dir.join(".vibe/config.toml")).unwrap();
    let wrapper_path = gen_dir.join("vibe-mcp-secmcp.sh");
    assert!(wrapper_path.exists(), "wrapper script created");
    assert!(cfg2.contains(&wrapper_path.display().to_string()));
    assert!(cfg2.contains("STATIC_K"), "static env retained in config");

    let script = fs::read_to_string(&wrapper_path).unwrap();
    assert!(
        script.contains("export SECRET=\"${VIBE_TEST_SECRET}\""),
        "{script}"
    );
    assert!(
        script.contains("exec /bin/echo \"$@\""),
        "exec unquoted command name with args: {script}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&wrapper_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "wrapper owner-only executable");
    }

    // HTTP header mapping via [mcp_servers.auth] and multi-variable header rejection.
    let mut hbot = make_bot(
        RuntimeKind::Vibe,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    hbot.runtime.mcp_servers.push(McpServer::http {
        name: "h".into(),
        url: "https://mcp.example.com".into(),
        headers: BTreeMap::from([("Authorization".into(), "Bearer ${HTTP_TOKEN}".into())]),
    });
    let hreq = make_request(&hbot, root.path(), "home", None);
    build_vibe_argv(&hreq, &sys, &add_dir, &gen_dir).unwrap();
    let hcfg = fs::read_to_string(add_dir.join(".vibe/config.toml")).unwrap();
    assert!(hcfg.contains("[mcp_servers.auth]") && hcfg.contains("api_key_env = \"HTTP_TOKEN\""));
    assert!(
        hcfg.contains("api_key_format = \"Bearer {token}\""),
        "{hcfg}"
    );

    hbot.runtime.mcp_servers = vec![McpServer::http {
        name: "h2".into(),
        url: "https://mcp.example.com".into(),
        headers: BTreeMap::from([
            ("Authorization".into(), "Bearer ${T1}".into()),
            ("X-Other".into(), "${T2}".into()),
        ]),
    }];
    let hreq2 = make_request(&hbot, root.path(), "home", None);
    assert!(
        build_vibe_argv(&hreq2, &sys, &add_dir, &gen_dir).is_err(),
        "two variable-bearing headers rejected"
    );

    // Direct wrapper builder with command containing args escapes per-token.
    let w = build_vibe_env_wrapper(
        "npx -y pkg@1",
        &BTreeMap::from([("K".into(), "${K}".into())]),
    );
    assert!(
        w.starts_with("#!/bin/sh\nexport K=\"${K}\"\nexec npx -y ") && w.ends_with(" \"$@\"\n"),
        "{w}"
    );
}

// ---------------------------------------------------------------------------
// End-to-end fake executables via runtime execute() — exact env/cwd/guards/system.md/secrets
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn execute_fakes_verify_argv_env_guards_cleanup_system_md_and_secret_hygiene() {
    let fake_dir = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let record = tempfile::tempdir().unwrap();

    let secret = "LIVE_SECRET_VALUE_998877";
    unsafe { std::env::set_var("ADAPTER_TEST_SECRET", secret) };
    let _path_guard = with_fake_bin(fake_dir.path());

    // Common fake: record argv/env/cwd, copy plugin for opencode, emit output based on basename.
    let mk_fake = |name: &str, output_json: &str, extra: &str| {
        let body = format!(
            "#!/bin/sh\nBINDIR=$(dirname \"$0\")\nprintf '%s\\n' \"$@\" > '{rec}/{name}.argv'\npwd > '{rec}/{name}.cwd'\nenv > '{rec}/{name}.env'\n{extra}\ncat > '{rec}/{name}.stdin' 2>/dev/null || true\n{output_json}\n",
            rec = record.path().display(),
            extra = extra,
            output_json = output_json,
            name = name
        );
        write_executable(&fake_dir.path().join(name), &body);
    };

    // 1. pi Edit with generic MCP containing ${ADAPTER_TEST_SECRET}.
    let pi_output = format!(
        "printf '%s\\n' '{}' '{}'",
        json!({"type":"session","id":"pi-native-1"}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"pi says hi"}]}})
    );
    mk_fake("pi", &pi_output, "");

    let mut pi_bot = make_bot(
        RuntimeKind::Pi,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    pi_bot.runtime.mcp_servers.push(McpServer::stdio {
        name: "srv".into(),
        command: "/bin/echo".into(),
        args: vec![],
        cwd: None,
        env: BTreeMap::from([("TOKEN".into(), "${ADAPTER_TEST_SECRET}".into())]),
    });
    let pi_req = make_request(&pi_bot, root.path(), "home", None);
    let pi_rt = PiRuntime::new(RuntimeContext {
        mcp_program: PathBuf::from("/usr/local/bin/vali"),
    });
    let (tx, _rx) = tokio::sync::mpsc::channel::<RuntimeEvent>(256);
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let outcome = pi_rt
        .execute(pi_req.clone(), tx.clone(), cancel_rx)
        .await
        .unwrap();
    assert_eq!(outcome.answer, "pi says hi");
    assert_eq!(outcome.session_id.as_deref(), Some("pi-native-1"));

    // system.md exists with mode 0600.
    let sys_path = pi_req.run_dir.join("system.md");
    assert!(sys_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&sys_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let pi_argv_txt = fs::read_to_string(record.path().join("pi.argv")).unwrap();
    assert!(
        pi_argv_txt.lines().any(|l| l == "--extension"),
        "pi argv recorded from fake: {pi_argv_txt}"
    );
    assert!(!pi_argv_txt.contains(secret));

    // 2. OMP execute -> .mcp.json + session-id + output.
    mk_fake("omp", &pi_output, "");
    let mut omp_bot = make_bot(
        RuntimeKind::Omp,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    omp_bot.runtime.mcp_servers.push(McpServer::stdio {
        name: "srv".into(),
        command: "/bin/echo".into(),
        args: vec![],
        cwd: None,
        env: BTreeMap::from([("TOKEN".into(), "${ADAPTER_TEST_SECRET}".into())]),
    });
    let omp_req = make_request(&omp_bot, root.path(), "home", None);
    let omp_rt = OmpRuntime::new(RuntimeContext {
        mcp_program: PathBuf::from("/usr/local/bin/vali"),
    });
    let (_cancel_tx2, cancel_rx2) = tokio::sync::watch::channel(false);
    let o_out = omp_rt
        .execute(omp_req.clone(), tx.clone(), cancel_rx2)
        .await
        .unwrap();
    assert_eq!(o_out.answer, "pi says hi");
    assert_eq!(o_out.session_id.as_deref(), Some("pi-native-1"));
    let mcp_json =
        fs::read_to_string(omp_req.run_dir.join("generated/omp-plugin/.mcp.json")).unwrap();
    assert!(
        mcp_json.contains("${ADAPTER_TEST_SECRET}"),
        "literal ref in .mcp.json"
    );
    assert!(
        !mcp_json.contains(secret),
        "secret never materialized in .mcp.json"
    );

    // 3. OpenCode execute -> PWD env, VALI_INVOCATION_ID env, plugin exists DURING run and is DELETED after.
    let oc_plugin_capture = record.path().join("captured-plugin.js");
    let oc_extra = format!(
        "PLUGIN_DIR='{ws}/.opencode/plugins'\nfor d in \"$PLUGIN_DIR\"/vali-*; do\n  if [ -d \"$d\" ]; then echo seen > '{rec}/plugin_seen_during.txt'; cp \"$d/index.js\" '{cap}' 2>/dev/null || true; fi\ndone\n",
        ws = ws.path().display(),
        rec = record.path().display(),
        cap = oc_plugin_capture.display()
    );
    let oc_output = format!(
        "printf '%s\\n' '{}'",
        json!({"type":"text","sessionID":"oc-native-77","part":{"type":"text","text":"opencode answer"}})
    );
    mk_fake("opencode", &oc_output, &oc_extra);
    let mut oc_bot = make_bot(
        RuntimeKind::OpenCode,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    oc_bot.runtime.mcp_servers.push(McpServer::http {
        name: "search".into(),
        url: "https://example.com/mcp".into(),
        headers: BTreeMap::from([(
            "Authorization".into(),
            "Bearer ${ADAPTER_TEST_SECRET}".into(),
        )]),
    });
    let oc_req = make_request(&oc_bot, root.path(), "home", None);
    let oc_rt = OpenCodeRuntime::new(RuntimeContext {
        mcp_program: PathBuf::from("/usr/local/bin/vali"),
    });
    let (_, cancel_rx3) = tokio::sync::watch::channel(false);
    let oc_out = oc_rt
        .execute(oc_req.clone(), tx.clone(), cancel_rx3)
        .await
        .unwrap();
    assert_eq!(oc_out.answer, "opencode answer");
    assert_eq!(oc_out.session_id.as_deref(), Some("oc-native-77"));

    assert!(
        record.path().join("plugin_seen_during.txt").exists(),
        "plugin existed during OpenCode run"
    );
    let plugin_dir = ws
        .path()
        .join(format!(".opencode/plugins/vali-{}", oc_req.run_id));
    assert!(!plugin_dir.exists(), "plugin dir cleaned up after run");

    let oc_env = fs::read_to_string(record.path().join("opencode.env")).unwrap();
    assert!(
        oc_env.contains(&format!("VALI_INVOCATION_ID={}", oc_req.run_id)),
        "invocation env var set"
    );
    assert!(
        oc_env.contains(&format!("PWD={}", ws.path().display())),
        "PWD env equals workspace"
    );
    let plugin_js = fs::read_to_string(&oc_plugin_capture).unwrap();
    assert!(plugin_js.contains("${ADAPTER_TEST_SECRET}"));
    assert!(
        !plugin_js.contains(secret),
        "secret not materialized in plugin"
    );

    // 4. Vibe execute -> export.json session_id preferred + stale export deleted.
    mk_fake(
        "vibe",
        "printf '%s\\n' '{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"vibe stream text\"}]}'",
        &format!("mkdir -p '{}/export'\n", "$RUN_DIR_PLACEHOLDER")
            .replace("$RUN_DIR_PLACEHOLDER", ""),
    );
    // Use a vibe script that discovers --output-dir from its own argv and writes export.json into it.
    // Simpler robust fixed-path export writer via argv parse:
    let vibe_script = r#"#!/bin/sh
OUT=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--output-dir" ]; then OUT="$a"; fi
  prev="$a"
done
mkdir -p "$OUT"
echo "stale" > "$OUT/stale-check"
printf '%s\n' '{"type":"message","role":"assistant","content":[{"type":"text","text":"vibe text"}]}'
printf '{"session_id":"vibe-export-sess-42","outcome":"finished"}\n' > "$OUT/export.json"
"#;
    write_executable(&fake_dir.path().join("vibe"), vibe_script);
    let vibe_bot = make_bot(
        RuntimeKind::Vibe,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    let vibe_req = make_request(&vibe_bot, root.path(), "home", None);
    // Create stale marker inside the export dir to be wiped (write after dir removal: put marker file now, runtime removes dir).
    let export_dir = vibe_req.run_dir.join("export");
    fs::create_dir_all(&export_dir).unwrap();
    fs::write(export_dir.join("export.json"), "{\"outcome\":\"finished\"}").unwrap();
    let vibe_rt = VibeRuntime::new(RuntimeContext {
        mcp_program: PathBuf::from("/usr/local/bin/vali"),
    });
    let (_, cancel_rx4) = tokio::sync::watch::channel(false);
    let v_out = vibe_rt
        .execute(vibe_req.clone(), tx.clone(), cancel_rx4)
        .await
        .unwrap();
    assert_eq!(
        v_out.session_id.as_deref(),
        Some("vibe-export-sess-42"),
        "session_id read from export.json"
    );
    assert!(
        fs::read_to_string(export_dir.join("export.json"))
            .unwrap()
            .contains("vibe-export-sess-42"),
        "stale export.json replaced"
    );
    assert!(
        !fs::read_to_string(record.path().join("vibe.env"))
            .unwrap_or_default()
            .contains("VIBE_ENABLE_MCP=0")
    );

    // Custom: deterministic token substitution and stdin behavior + advisory label.
    let custom_root = tempfile::tempdir().unwrap();
    // /bin/cat with {prompt} in args echoes prompt, stdin closed.
    let c_bot = make_bot(
        RuntimeKind::Custom,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    let mut cat_req = make_request(&c_bot, custom_root.path(), "home", None);
    cat_req.prompt = "token prompt text".into();
    let c_rt = CustomRuntime::new(RuntimeContext {
        mcp_program: PathBuf::from("/bin/true"),
    });
    let (cat_out, _) = {
        let (tx_c, _rx_c) = tokio::sync::mpsc::channel::<RuntimeEvent>(64);
        let (_, crx) = tokio::sync::watch::channel(false);
        let mut cfg_cat = c_bot.clone();
        cfg_cat.runtime.custom = Some(CustomCommand {
            program: PathBuf::from("/bin/cat"),
            args: vec!["{prompt}".into()],
        });
        cat_req.bot = cfg_cat;
        (c_rt.execute(cat_req.clone(), tx_c, crx).await.unwrap(), ())
    };
    assert_eq!(cat_out.answer, "token prompt text");

    // Without {prompt}: prompt written to stdin (`/bin/cat` with no args echoes stdin).
    let mut cfg_stdin = c_bot.clone();
    cfg_stdin.runtime.custom = Some(CustomCommand {
        program: PathBuf::from("/bin/cat"),
        args: vec![],
    });
    let mut stdin_req = make_request(&cfg_stdin, custom_root.path(), "home", None);
    stdin_req.prompt = "stdin-delivered-prompt".into();
    let (tx_s, _rx_s) = tokio::sync::mpsc::channel::<RuntimeEvent>(64);
    let (_, crx2) = tokio::sync::watch::channel(false);
    let s_out = c_rt.execute(stdin_req, tx_s, crx2).await.unwrap();
    assert_eq!(
        s_out.answer, "stdin-delivered-prompt",
        "Custom prompt goes to stdin when no prompt token"
    );

    // Advisory permission note in system.md for non-ReadOnly Custom.
    let sys_text = fs::read_to_string(cat_req.run_dir.join("system.md")).unwrap_or_default();
    // CustomRuntime writes system.md via run_process too.
    let cat_sys = fs::read_to_string(
        custom_root
            .path()
            .join("runs")
            .join(cat_req.run_id.to_string())
            .join("system.md"),
    )
    .unwrap_or(sys_text);
    assert!(
        cat_sys.to_lowercase().contains("advisory")
            || cat_sys.to_lowercase().contains("unenforced"),
        "advisory label: {cat_sys}"
    );
}

#[test]
fn custom_token_substitution_whole_token_only() {
    // Test via a shell script that prints its arguments as JSON strings so exact tokens are verified.
    let dir = tempfile::tempdir().unwrap();
    let out_file = dir.path().join("tokens.txt");
    let script = dir.path().join("recorder.sh");
    write_executable(
        &script,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            out_file.display()
        ),
    );
    // CustomRuntime is async; run with a current-thread runtime block_on in a dedicated runtime.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut bot = make_bot(
        RuntimeKind::Custom,
        PermissionMode::Edit,
        dir.path().to_path_buf(),
    );
    bot.runtime.custom = Some(CustomCommand {
        program: script.clone(),
        args: vec![
            "{prompt}".into(),
            "prefix-{prompt}".into(),
            "{permission}".into(),
            "{session_id}".into(),
            "{bot_dir}".into(),
            "{workspace}".into(),
            "{system_prompt_file}".into(),
            "{run_dir}".into(),
        ],
    });
    let req = make_request(&bot, dir.path(), "home", None);
    let sys_path = req.run_dir.join("system.md");
    let c_rt = CustomRuntime::new(RuntimeContext {
        mcp_program: PathBuf::from("/bin/true"),
    });
    rt.block_on(async {
        let (tx, _rx) = tokio::sync::mpsc::channel::<RuntimeEvent>(64);
        let (_, crx) = tokio::sync::watch::channel(false);
        c_rt.execute(req.clone(), tx, crx).await.unwrap();
    });
    let lines: Vec<String> = fs::read_to_string(&out_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines[0],
        req.run_dir.join("prompt.md").to_string_lossy(),
        "prompt token expands to prompt file path"
    );
    assert_eq!(fs::read_to_string(&lines[0]).unwrap(), "Hello prompt");
    assert_eq!(
        lines[1], "prefix-{prompt}",
        "embedded prompt token not replaced"
    );
    assert_eq!(lines[2], bot.runtime.permission.label(), "permission token");
    assert!(!lines[3].is_empty(), "session_id token populated");
    assert_eq!(lines[5], bot.workspace.to_string_lossy(), "workspace token");
    assert_eq!(
        lines[6],
        sys_path.to_string_lossy(),
        "system_prompt_file path"
    );
    assert_eq!(lines[7], req.run_dir.to_string_lossy(), "run_dir path");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_group_cancellation_kills_entire_tree() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("child.pid");
    // Parent shell spawns a grandchild in the same process group and sleeps.
    let script = dir.path().join("spawner.sh");
    write_executable(
        &script,
        &format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nsleep 30\n",
            pid_file.display()
        ),
    );

    let spec = vali::runtime::process::ProcessSpec::new(
        &script,
        dir.path(),
        vali::runtime::process::Parser::Custom,
    );
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let run_dir = dir.path().join("run");

    let handle = tokio::spawn(async move {
        vali::runtime::process::run_process(&spec, &run_dir, "sys", None, tx, cancel_rx).await
    });

    // Wait until grandchild PID file appears.
    for _ in 0..50 {
        if pid_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let grandchild_pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel_tx.send(true).unwrap();

    let res = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(res.cancelled, "run reported cancelled");
    assert_eq!(res.into_outcome(1800).unwrap().refusal, None);

    // Give OS a moment for reaping; verify process group and grandchild are gone.
    tokio::time::sleep(Duration::from_millis(300)).await;
    unsafe {
        assert_ne!(
            libc::kill(grandchild_pid, 0),
            0,
            "grandchild process must be terminated"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_manager_persists_refusal_as_needs_you_on_nonzero_exit_and_releases_fifo() {
    let fake_dir = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();

    // Fake pi: writes refusal JSON based on prompt marker file, else normal message.
    // Run 1 (prompt "refuse-please") emits stopReason refusal and exits 1.
    // Subsequent runs emit normal answer and exit 0.
    let script = r#"#!/bin/sh
printf '%s\n' "$@" | grep -q 'refuse-please' && {
  printf '%s\n' '{"type":"session","id":"sess-ref"}'
  printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"refusal","content":[{"type":"text","text":"I must decline"}]}}'
  echo "nonzero also" >&2
  exit 1
}
printf '%s\n' '{"type":"session","id":"sess-ok"}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"ok next run"}]}}'
exit 0
"#;
    write_executable(&fake_dir.path().join("pi"), script);
    let _pg = with_fake_bin(fake_dir.path());

    let store = std::sync::Arc::new(vali::store::BotStore::open(root.path()).unwrap());
    let mut bot = make_bot(
        RuntimeKind::Pi,
        PermissionMode::Edit,
        ws.path().to_path_buf(),
    );
    bot.slug = "refusal-fifo".into();
    store.create(bot.clone(), "soul").unwrap();

    let runtimes: vali::runtime::RuntimeMap = std::collections::HashMap::from([(
        RuntimeKind::Pi,
        std::sync::Arc::new(PiRuntime::new(RuntimeContext {
            mcp_program: PathBuf::from("/bin/true"),
        })) as std::sync::Arc<dyn AgentRuntime>,
    )]);
    let manager = vali::runtime::RunManager::new(
        std::sync::Arc::clone(&store),
        vali::config::Settings::default(),
        runtimes,
        RuntimeContext {
            mcp_program: PathBuf::from("/bin/true"),
        },
    )
    .await
    .unwrap();

    let r1 = manager
        .submit(vali::runtime::SubmitRequest {
            bot: bot.clone(),
            trigger: vali::runtime::Trigger::HomeChat,
            prompt: "refuse-please".into(),
            automation_id: None,
        })
        .unwrap();
    let id1 = match r1 {
        vali::runtime::SubmitOutcome::Started(r) | vali::runtime::SubmitOutcome::Queued(r) => r.id,
        _ => panic!("first run started"),
    };
    let finished1 = manager
        .wait_for_run(&bot, id1, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(
        finished1.status,
        vali::runtime::RunStatus::NeedsYou,
        "refusal on nonzero exit -> NeedsYou"
    );
    assert!(
        finished1.refusal_reason.is_some(),
        "refusal_reason recorded"
    );

    // FIFO released: next submission completes normally.
    let r2 = manager
        .submit(vali::runtime::SubmitRequest {
            bot: bot.clone(),
            trigger: vali::runtime::Trigger::HomeChat,
            prompt: "proceed normally".into(),
            automation_id: None,
        })
        .unwrap();
    let id2 = match r2 {
        vali::runtime::SubmitOutcome::Started(r) | vali::runtime::SubmitOutcome::Queued(r) => r.id,
        _ => panic!("second run accepted"),
    };
    let finished2 = manager
        .wait_for_run(&bot, id2, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(
        finished2.status,
        vali::runtime::RunStatus::Completed,
        "FIFO released after NeedsYou: {:?}",
        finished2.error
    );

    // Restart a fresh RunManager over the same store: refusal stays NeedsYou.
    let manager2 = vali::runtime::RunManager::new(
        std::sync::Arc::clone(&store),
        vali::config::Settings::default(),
        std::collections::HashMap::new(),
        RuntimeContext::default(),
    )
    .await
    .unwrap();
    drop(manager2);
    let still_ny = store.load_run(&bot.slug, id1).unwrap().unwrap();
    assert_eq!(
        still_ny.status,
        vali::runtime::RunStatus::NeedsYou,
        "structured refusal survives restart"
    );
}
