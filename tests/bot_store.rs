//! BotStore round-trips, uniqueness, corruption safety, permissions,
//! secret reference hygiene, and marked-only OpenCode plugin deletion.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Local, Utc};
use vali::atomic;
use vali::bot::{
    Automation, BotConfig, CustomCommand, DriverKind, EmbeddedProvider, ForsetiConfig, McpServer,
    OutboundMethod, OutboundWebhook, PermissionMode, RuntimeKind,
};
use vali::store::{BotStore, OPENCODE_PLUGIN_HEADER, StoreError, default_bot_config};

fn make_workspace() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn base_config(name: &str, kind: RuntimeKind, ws: &Path) -> BotConfig {
    let mut cfg = default_bot_config(name, ws.to_path_buf(), kind);
    cfg.runtime.permission = PermissionMode::Edit;
    cfg
}

#[test]
fn round_trip_all_variants() {
    let root = make_workspace();
    let store = BotStore::open(root.path().join("home")).unwrap();

    let kinds = [
        RuntimeKind::Pi,
        RuntimeKind::OpenCode,
        RuntimeKind::Omp,
        RuntimeKind::Vibe,
        RuntimeKind::Custom,
        RuntimeKind::Forseti,
    ];
    let perms = [
        PermissionMode::ReadOnly,
        PermissionMode::Edit,
        PermissionMode::FullAccess,
    ];
    let drivers = [
        DriverKind::Embedded,
        DriverKind::Pi,
        DriverKind::OpenCode,
        DriverKind::Omp,
        DriverKind::Vibe,
        DriverKind::Custom,
    ];
    let methods = [
        OutboundMethod::Post,
        OutboundMethod::Put,
        OutboundMethod::Patch,
    ];

    for (i, kind) in kinds.iter().enumerate() {
        let ws = make_workspace();
        let mut cfg = base_config(&format!("Bot {i}"), *kind, ws.path());
        cfg.runtime.permission = perms[i % 3];
        if *kind == RuntimeKind::Custom {
            cfg.runtime.custom = Some(CustomCommand {
                program: PathBuf::from("/bin/cat"),
                args: vec!["{prompt}".to_string()],
            });
        }
        if *kind == RuntimeKind::Forseti {
            cfg.runtime.forseti = Some(ForsetiConfig {
                workflow: PathBuf::from("workflows/flow.forseti.json"),
                driver: drivers[i % drivers.len()],
                database: Some(root.path().join("db").join("forseti.redb")),
                embedded: Some(EmbeddedProvider::default()),
            });
        }
        cfg.runtime.mcp_servers = vec![
            McpServer::stdio {
                name: format!("stdio_srv_{i}"),
                command: "npx".to_string(),
                args: vec!["-y".into(), "@example/mcp".into()],
                cwd: Some(ws.path().to_path_buf()),
                env: BTreeMap::from([("API_TOKEN".into(), "${API_TOKEN}".into())]),
            },
            McpServer::http {
                name: format!("http_srv_{i}"),
                url: "https://mcp.example.com/sse".into(),
                headers: BTreeMap::from([("Authorization".into(), "Bearer ${MCP_TOKEN}".into())]),
            },
        ];
        let mut headers = BTreeMap::new();
        headers.insert("X-Api-Key".to_string(), "${OUTBOUND_KEY}".to_string());
        cfg.webhooks.outbound.push(OutboundWebhook {
            name: format!("hook_{i}"),
            url: "https://example.com/hook".into(),
            method: methods[i % 3],
            headers,
            enabled: true,
        });
        cfg.webhooks = {
            let mut w = cfg.webhooks.clone();
            w.bearer_sha256 = None;
            w
        };
        cfg.automations.push(Automation {
            id: uuid::Uuid::new_v4(),
            name: "morning".into(),
            prompt: "summarize".into(),
            cron: "*/15 * * * *".into(),
            enabled: true,
            next_run_at: Local::now() + chrono::Duration::minutes(10),
            last_run_at: None,
        });

        store.create(cfg.clone(), "SOUL body").unwrap();
        let loaded = store.load(&cfg.slug).unwrap();
        assert_eq!(loaded, cfg, "round trip mismatch for {:?}", kind);
    }
}

#[test]
fn embedded_provider_defaults_come_from_agent_definition() {
    let p = EmbeddedProvider::default();
    let a = forseti::model::AgentDefinition::default();
    assert_eq!(p.base_url, a.base_url);
    assert_eq!(p.api_key_env, a.api_key_env);
    assert_eq!(p.efficient_model, a.efficient_model);
    assert_eq!(p.capable_model, a.capable_model);
}

#[test]
fn rejects_duplicate_names_case_insensitive_and_slugs_without_partial_dirs() {
    let root = make_workspace();
    let store = BotStore::open(root.path().join("home")).unwrap();
    let ws = make_workspace();

    let cfg1 = base_config("Unique Bot", RuntimeKind::Pi, ws.path());
    store.create(cfg1.clone(), "soul").unwrap();

    // Case-insensitive name conflict.
    let mut cfg2 = base_config("UNIQUE bot", RuntimeKind::Pi, ws.path());
    cfg2.slug = "other-slug".into();
    let err = store.create(cfg2, "soul").unwrap_err();
    assert!(matches!(err, StoreError::NameConflict(_)));
    assert!(!store.bot_dir("other-slug").exists());

    // Same slug conflict; target dir contents must remain untouched.
    let mut cfg3 = base_config("Other Name", RuntimeKind::Pi, ws.path());
    cfg3.slug = cfg1.slug.clone();
    let err = store.create(cfg3, "other soul").unwrap_err();
    assert!(matches!(err, StoreError::SlugConflict(_)));
    assert_eq!(
        fs::read_to_string(store.bot_dir(&cfg1.slug).join("SOUL.md")).unwrap(),
        "soul"
    );

    // No leftover staging directories.
    let staging_count = fs::read_dir(store.bots_dir())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
        .count();
    assert_eq!(staging_count, 0);
}

#[test]
fn slug_and_name_validation_rules() {
    let ws = make_workspace();
    let mut cfg = base_config("ok", RuntimeKind::Pi, ws.path());

    for bad_slug in ["", "UPPER", "-lead", "1ok?"] {
        cfg.slug = bad_slug.to_string();
        assert!(
            cfg.validate().is_err(),
            "slug {bad_slug} should be rejected"
        );
    }
    cfg.slug = "good-slug".into();
    cfg.slug = format!("a{}", "b".repeat(48));
    assert!(cfg.validate().is_ok(), "49-char slug max is valid");
    cfg.slug.push('b');
    assert!(cfg.validate().is_err(), "50-char slug rejected");

    cfg = base_config("ok", RuntimeKind::Pi, ws.path());
    cfg.runtime.mcp_servers = vec![McpServer::stdio {
        name: "forseti".into(),
        command: "x".into(),
        args: vec![],
        cwd: None,
        env: BTreeMap::new(),
    }];
    assert!(
        cfg.validate().is_err(),
        "reserved MCP name forseti rejected"
    );

    cfg.runtime.mcp_servers = vec![McpServer::http {
        name: "vali".into(),
        url: "http://127.0.0.1:1234".into(),
        headers: BTreeMap::new(),
    }];
    assert!(cfg.validate().is_err(), "reserved MCP name vali rejected");

    // Duplicate MCP names.
    cfg.runtime.mcp_servers = vec![
        McpServer::http {
            name: "dup".into(),
            url: "http://127.0.0.1:1234".into(),
            headers: BTreeMap::new(),
        },
        McpServer::http {
            name: "dup".into(),
            url: "http://127.0.0.1:1235".into(),
            headers: BTreeMap::new(),
        },
    ];
    assert!(cfg.validate().is_err(), "duplicate MCP names rejected");

    // Outbound URLs must be absolute HTTP(S) and names validated.
    cfg.runtime.mcp_servers.clear();
    cfg.webhooks.outbound = vec![OutboundWebhook {
        name: "o1".into(),
        url: "ftp://example.com".into(),
        method: OutboundMethod::Post,
        headers: BTreeMap::new(),
        enabled: true,
    }];
    assert!(cfg.validate().is_err(), "non-http outbound URL rejected");
    cfg.webhooks.outbound[0].url = "https://example.com/hook".into();
    assert!(cfg.validate().is_ok());

    // Inbound digest requirements.
    cfg.webhooks.inbound_enabled = true;
    cfg.webhooks.bearer_sha256 = None;
    assert!(cfg.validate().is_err(), "inbound requires digest");
    cfg.webhooks.bearer_sha256 = Some("abc".into());
    assert!(cfg.validate().is_ok());
    cfg.webhooks.set_inbound_enabled(false);
    assert!(
        cfg.webhooks.bearer_sha256.is_none(),
        "disabling clears digest"
    );

    // Nonexistent workspace rejected.
    cfg.workspace = PathBuf::from("/nonexistent/vali/workspace/xyz");
    assert!(cfg.validate().is_err());
}

#[test]
fn corrupt_config_is_reported_and_never_overwritten() {
    let root = make_workspace();
    let store = BotStore::open(root.path().join("home")).unwrap();
    let ws = make_workspace();
    let cfg = base_config("Corrupt Me", RuntimeKind::Pi, ws.path());
    store.create(cfg.clone(), "soul").unwrap();

    let toml_path = store.bot_dir(&cfg.slug).join("bot.toml");
    let garbage = "this is not = [ valid toml !!!\n";
    fs::write(&toml_path, garbage).unwrap();

    let entries = store.list_bots().unwrap();
    let entry = entries.iter().find(|e| e.slug == cfg.slug).unwrap();
    assert!(entry.is_corrupt());
    assert!(entry.error.is_some());

    assert!(matches!(
        store.load(&cfg.slug),
        Err(StoreError::CorruptConfig(_, _))
    ));
    assert!(matches!(
        store.update(cfg),
        Err(StoreError::CorruptConfig(_, _))
    ));
    assert_eq!(
        fs::read_to_string(&toml_path).unwrap(),
        garbage,
        "corrupt file untouched"
    );
}

#[cfg(unix)]
#[test]
fn permissions_stay_0600_and_0700_after_atomic_rewrites() {
    use std::os::unix::fs::PermissionsExt;

    let root = make_workspace();
    let store = BotStore::open(root.path().join("home")).unwrap();
    let ws = make_workspace();
    let cfg = base_config("Perm Bot", RuntimeKind::Pi, ws.path());
    store.create(cfg.clone(), "soul").unwrap();

    let mode_of = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode_of(&store.bot_dir(&cfg.slug)), 0o700);
    assert_eq!(mode_of(&store.bot_dir(&cfg.slug).join("bot.toml")), 0o600);

    // Simulate an accidental permissive chmod, then overwrite atomically.
    // Concurrent writes to the same path must never collide on temp files.
    let concurrent_target = store.bot_dir(&cfg.slug).join("concurrent.txt");
    std::thread::scope(|s| {
        for i in 0..8usize {
            let target = &concurrent_target;
            s.spawn(move || {
                for _ in 0..20 {
                    atomic::write_atomic(
                        target,
                        format!("writer-{i}-{}", "z".repeat(4096)).as_bytes(),
                    )
                    .unwrap();
                }
            });
        }
    });
    let final_contents = fs::read_to_string(&concurrent_target).unwrap();
    assert!(
        final_contents.starts_with("writer-") && final_contents.len() == "writer-0-".len() + 4096
    );
    let leftover_tmps = fs::read_dir(store.bot_dir(&cfg.slug))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .count();
    assert_eq!(leftover_tmps, 0, "no temp files left behind");
    let toml_path = store.bot_dir(&cfg.slug).join("bot.toml");
    fs::set_permissions(&toml_path, fs::Permissions::from_mode(0o644)).unwrap();
    store.update(cfg).unwrap();
    assert_eq!(mode_of(&toml_path), 0o600, "rewrite must not leave 0644");

    // Direct atomic writer also tightens permissions.
    fs::set_permissions(&toml_path, fs::Permissions::from_mode(0o666)).unwrap();
    atomic::write_atomic(&toml_path, b"version = 1\n").unwrap();
    assert_eq!(mode_of(&toml_path), 0o600);
}

#[test]
fn secret_references_stay_unexpanded_in_config_and_generated_files() {
    let root = make_workspace();
    let store = BotStore::open(root.path().join("home")).unwrap();
    let ws = make_workspace();

    unsafe { std::env::set_var("VALI_TEST_SECRET_TOKEN", "super-secret-plain-value-123") };
    let mut cfg = base_config("Secrets Bot", RuntimeKind::Pi, ws.path());
    cfg.runtime.mcp_servers.push(McpServer::stdio {
        name: "sec".into(),
        command: "/bin/echo".into(),
        args: vec![],
        cwd: None,
        env: BTreeMap::from([("TOKEN".into(), "${VALI_TEST_SECRET_TOKEN}".into())]),
    });
    cfg.webhooks.outbound.push(OutboundWebhook {
        name: "out".into(),
        url: "https://example.com".into(),
        method: OutboundMethod::Post,
        headers: BTreeMap::from([(
            "Authorization".into(),
            "Bearer ${VALI_TEST_SECRET_TOKEN}".into(),
        )]),
        enabled: true,
    });

    store.create(cfg.clone(), "soul").unwrap();
    let raw = fs::read_to_string(store.bot_dir(&cfg.slug).join("bot.toml")).unwrap();
    assert!(raw.contains("${VALI_TEST_SECRET_TOKEN}"));
    assert!(raw.contains("Bearer ${VALI_TEST_SECRET_TOKEN}"));
    assert!(
        !raw.contains("super-secret-plain-value-123"),
        "expanded secret never persisted"
    );
    assert_eq!(store.load(&cfg.slug).unwrap(), cfg);
    assert!(cfg.preflight_env().is_ok());

    // Preflight fails when a referenced variable is unset.
    unsafe { std::env::remove_var("VALI_TEST_SECRET_TOKEN") };
    assert!(cfg.preflight_env().is_err());

    // Malformed env reference rejected by validation.
    cfg.runtime.mcp_servers = vec![McpServer::http {
        name: "bad".into(),
        url: "https://example.com".into(),
        headers: BTreeMap::from([("Authorization".into(), "Bearer ${UNCLOSED".into())]),
    }];
    assert!(cfg.validate().is_err());
}

#[test]
fn delete_requires_confirmation_and_no_active_work_and_removes_only_marked_plugins() {
    let root = make_workspace();
    let store = BotStore::open(root.path().join("home")).unwrap();
    let ws = make_workspace();

    let cfg = base_config("Delete Bot", RuntimeKind::OpenCode, ws.path());
    store.create(cfg.clone(), "soul").unwrap();
    // Store-owned session data inside bot dir.
    store
        .save_sessions(
            &cfg.slug,
            &BTreeMap::from([("home".into(), "native-1".into())]),
        )
        .unwrap();

    let plugins = ws.path().join(".opencode/plugins");
    let make_plugin = |dir_name: &str, line1: &str, line2: &str| {
        let d = plugins.join(dir_name);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("index.js"),
            format!("{line1}\n{line2}\nexport default {{}};\n"),
        )
        .unwrap();
    };
    // Matches this bot.
    make_plugin(
        "vali-mine",
        OPENCODE_PLUGIN_HEADER,
        &format!("// bot-id: {}", cfg.id),
    );
    // Different bot ID — must survive.
    let other_uuid = uuid::Uuid::new_v4();
    make_plugin(
        "vali-other",
        OPENCODE_PLUGIN_HEADER,
        &format!("// bot-id: {other_uuid}"),
    );
    // Wrong first line marker — must survive.
    make_plugin(
        "vali-unmarked",
        "// Hand-written",
        &format!("// bot-id: {}", cfg.id),
    );
    // Non vali- directory with matching id — must survive.
    make_plugin(
        "keep-me",
        OPENCODE_PLUGIN_HEADER,
        &format!("// bot-id: {}", cfg.id),
    );

    // Refused without confirmation or with active work.
    assert!(matches!(
        store.delete(&cfg.slug, false, false),
        Err(StoreError::ConfirmationRequired)
    ));
    assert!(matches!(
        store.delete(&cfg.slug, true, true),
        Err(StoreError::ActiveWork)
    ));
    assert!(store.bot_dir(&cfg.slug).exists());

    store.delete(&cfg.slug, true, false).unwrap();
    assert!(
        !store.bot_dir(&cfg.slug).exists(),
        "managed bot dir removed"
    );
    assert!(
        !plugins.join("vali-mine").exists(),
        "this bot's marked plugin removed"
    );
    assert!(
        plugins.join("vali-other").exists(),
        "other bot's plugin kept"
    );
    assert!(
        plugins.join("vali-unmarked").exists(),
        "unmarked plugin kept"
    );
    assert!(plugins.join("keep-me").exists(), "non-vali dir kept");
}

#[test]
fn worker_sessions_and_run_history_persist() {
    let root = make_workspace();
    let store = BotStore::open(root.path().join("home")).unwrap();
    let ws = make_workspace();
    let cfg = base_config("Run Bot", RuntimeKind::Pi, ws.path());
    store.create(cfg.clone(), "soul").unwrap();

    let id1 = uuid::Uuid::new_v4();
    let mut r1 = vali::runtime::RunRecord::queued(
        id1,
        &cfg,
        vali::runtime::Trigger::HomeChat,
        "hello".into(),
        Utc::now().timestamp_millis(),
    );
    r1.status = vali::runtime::RunStatus::Completed;
    store.save_run(&cfg.slug, &r1).unwrap();

    let task_id = forseti::model::TaskId(uuid::Uuid::new_v4());
    store
        .update_worker_session(&cfg.slug, id1, task_id, "worker-native-1")
        .unwrap();

    let loaded = store.load_run(&cfg.slug, id1).unwrap().unwrap();
    assert_eq!(
        loaded
            .worker_sessions
            .get(&task_id.0.to_string())
            .map(String::as_str),
        Some("worker-native-1")
    );

    // Runtime/model/workspace change invalidates home mapping.
    store
        .save_sessions(
            &cfg.slug,
            &BTreeMap::from([("home".into(), "h1".into()), ("other".into(), "k1".into())]),
        )
        .unwrap();
    let mut changed = cfg.clone();
    changed.runtime.model = Some("new-model".into());
    store.update(changed).unwrap();
    let sessions = store.load_sessions(&cfg.slug).unwrap();
    assert!(
        !sessions.contains_key("home"),
        "home session invalidated on model change"
    );
    assert_eq!(sessions.get("other").map(String::as_str), Some("k1"));
}
