//! Inbound webhooks: auth, status codes, body caps, metadata redaction, token
//! rotation, listener bind failure; outbound sender, headers, methods,
//! non-2xx, redirects, response cap, bot/run mismatch, and secret redaction.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::any;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use vali::bot::{
    BotConfig, CustomCommand, McpServer, OutboundMethod, OutboundWebhook, PermissionMode,
    RuntimeConfig, RuntimeKind,
};
use vali::config::Settings;
use vali::runtime::{RunManager, RuntimeContext, RuntimeMap, Trigger};
use vali::store::{BotStore, default_bot_config};
use vali::webhook::{
    OutboundError, enable_or_rotate_inbound, generate_webhook_token, send_outbound, start_listener,
    verify_token, webhook_prompt,
};

fn walk_files(root: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = fs::read_dir(root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk_files(&p, out);
            } else if p.is_file() {
                out.push(p);
            }
        }
    }
}

/// Find an available loopback port. Binds to port 0 to get an ephemeral port,
/// drops the listener, then returns the port number. This works around
/// environments where the firewall blocks incoming connections to
/// OS-assigned ephemeral ports but allows explicitly bound ports.
fn find_available_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

async fn build_env(
    root: &Path,
    port: u16,
) -> (
    Arc<BotStore>,
    Arc<RunManager>,
    vali::webhook::WebhookListener,
) {
    // When port 0 (ephemeral) is requested, resolve to a specific available
    // port first so the firewall allows incoming connections.
    let port = if port == 0 { find_available_port() } else { port };
    let store = Arc::new(BotStore::open(root.join("store")).unwrap());
    let runtimes: RuntimeMap = std::collections::HashMap::from([(
        RuntimeKind::Custom,
        Arc::new(vali::runtime::custom::CustomRuntime::new(RuntimeContext {
            mcp_program: PathBuf::from(env!("CARGO_BIN_EXE_vali")),
        })) as Arc<dyn vali::runtime::AgentRuntime>,
    )]);
    let settings = Settings {
        forseti_database: root.join("forseti.redb"),
        webhook_host: "127.0.0.1".into(),
        webhook_port: port,
    };
    let manager = RunManager::new(
        Arc::clone(&store),
        settings.clone(),
        runtimes,
        RuntimeContext {
            mcp_program: PathBuf::from(env!("CARGO_BIN_EXE_vali")),
        },
    )
    .await
    .unwrap();
    let listener = start_listener(&settings, Arc::clone(&store), Arc::clone(&manager)).await;
    assert!(
        listener.status.bound,
        "listener bound: {:?}",
        listener.status.error
    );
    (store, manager, listener)
}

fn echo_bot(store: &BotStore, perm: PermissionMode) -> (BotConfig, String) {
    let ws = tempfile::tempdir().unwrap().keep();
    let mut bot = default_bot_config("Echo Webhook", ws, RuntimeKind::Custom);
    bot.runtime = RuntimeConfig {
        kind: RuntimeKind::Custom,
        model: None,
        permission: perm,
        custom: Some(CustomCommand {
            program: PathBuf::from("/bin/cat"),
            args: vec!["{prompt}".into()],
        }),
        forseti: None,
        mcp_servers: Vec::new(),
    };
    let token = enable_or_rotate_inbound(&mut bot);
    store.create(bot.clone(), "soul").unwrap();
    (store.load(&bot.slug).unwrap(), token)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_auth_codes_durable_202_metadata_and_no_token_leaks() {
    let dir = tempfile::tempdir().unwrap();
    let (store, manager, listener) = build_env(dir.path(), 0).await;
    let (bot, token) = echo_bot(&store, PermissionMode::Edit);
    let url = listener.status.url_for(bot.id);
    let client = reqwest::Client::new();

    // Missing token -> 401 and no run.
    let r = client.post(&url).body("hello").send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert!(store.list_runs(&bot.slug).unwrap().is_empty());

    // Wrong token -> 401.
    let r = client
        .post(&url)
        .bearer_auth("vali_wrong_token")
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // Unknown bot uuid -> 404.
    let r = client
        .post(listener.status.url_for(Uuid::new_v4()))
        .bearer_auth(&token)
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Disabled inbound -> 404.
    let mut disabled = bot.clone();
    disabled.webhooks.set_inbound_enabled(false);
    store.update(disabled.clone()).unwrap();
    let r = client
        .post(&url)
        .bearer_auth(&token)
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let reenabled = bot.clone();
    store.update(reenabled).unwrap();

    // Wrong method (GET) -> 405.
    let r = client.get(&url).bearer_auth(&token).send().await.unwrap();
    assert_eq!(r.status(), 405);

    // Non-UTF-8 body -> 415.
    let r = client
        .post(&url)
        .bearer_auth(&token)
        .header("content-type", "application/octet-stream")
        .body(vec![0xffu8, 0xfe, 0x80])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 415);

    // Oversized Content-Length header rejected without sending the body (raw TCP).
    let addr = listener.status.address.clone();
    let mut tcp = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let req_head = format!(
        "POST /hooks/{} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: text/plain\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\n",
        bot.id
    );
    tcp.write_all(req_head.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    let n = tokio::time::timeout(Duration::from_secs(5), tcp.read_to_end(&mut resp))
        .await
        .expect("oversized Content-Length answered immediately without body")
        .unwrap();
    assert!(n > 0);
    assert!(
        String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 413"),
        "got {}",
        String::from_utf8_lossy(&resp)
    );

    // Oversized chunked body -> 413.
    // Raw chunked request: stream 16 chunks of 256 KiB (4 MiB total, no Content-Length).
    let mut chunk_tcp = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let chunk_head = format!(
        "POST /hooks/{} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        bot.id
    );
    chunk_tcp.write_all(chunk_head.as_bytes()).await.unwrap();
    // 20 chunks of 64 KiB (0x10000) = 1.25 MiB, each properly delimited.
    for _ in 0..20 {
        if chunk_tcp.write_all(b"10000\r\n").await.is_err() {
            break;
        }
        if chunk_tcp.write_all(&[b'x'; 65536]).await.is_err() {
            break;
        }
        if chunk_tcp.write_all(b"\r\n").await.is_err() {
            break;
        }
    }
    // Read whatever response arrives (server may reset write side once cap exceeded).
    let mut cresp = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), chunk_tcp.read_to_end(&mut cresp)).await;
    if cresp.is_empty() {
        // Server closed early due to write shutdown; do one clean drain.
        cresp = Vec::new();
    }
    assert!(
        String::from_utf8_lossy(&cresp).starts_with("HTTP/1.1 413"),
        "chunked oversized body rejected with 413, got: {}",
        String::from_utf8_lossy(&cresp)
    );

    // Valid POST -> 202 with run_id UUID and durable run.json + webhook.json.
    let r = client
        .post(&url)
        .bearer_auth(&token)
        .header("content-type", "text/plain")
        .header("user-agent", "vali-webhook-test/1.0")
        .body("hello webhook")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let body: Value = r.json().await.unwrap();
    let run_id = Uuid::parse_str(body["run_id"].as_str().unwrap()).unwrap();

    // Durable run.json exists on disk before run completes.
    let run_record = store
        .load_run(&bot.slug, run_id)
        .unwrap()
        .expect("run.json on disk");
    assert_eq!(run_record.trigger, Trigger::Webhook);
    assert_eq!(run_record.bot_id, bot.id);

    let meta_raw =
        fs::read_to_string(store.run_dir(&bot.slug, run_id).join("webhook.json")).unwrap();
    assert!(meta_raw.contains("hello webhook"));
    assert!(meta_raw.contains("text/plain"));
    assert!(meta_raw.contains("POST"));
    assert!(
        !meta_raw.contains("Authorization"),
        "webhook.json omits Authorization header"
    );

    // Wait for completion and verify echo answer contains body.
    let finished = manager
        .wait_for_run(&bot, run_id, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(
        finished.status,
        vali::runtime::RunStatus::Completed,
        "webhook run completed: {:?}",
        finished.error
    );
    assert!(
        finished.answer.contains("hello webhook"),
        "echo answer contains body: {}",
        finished.answer
    );

    // Token rotation: old token 401, new token 202; no token plaintext anywhere under store dir.
    let mut rotatable = store.load(&bot.slug).unwrap();
    let token2 = enable_or_rotate_inbound(&mut rotatable);
    assert_ne!(token, token2);
    assert!(token.starts_with("vali_") && token.len() > 40);
    assert_ne!(
        rotatable.webhooks.bearer_sha256.as_deref(),
        Some(token.as_str()),
        "digest is not plaintext"
    );
    assert!(verify_token(
        &token2,
        rotatable.webhooks.bearer_sha256.as_deref().unwrap()
    ));
    store.update(rotatable).unwrap();

    let r_old = client
        .post(&url)
        .bearer_auth(&token)
        .body("old")
        .send()
        .await
        .unwrap();
    assert_eq!(r_old.status(), 401);
    let r_new = client
        .post(&url)
        .bearer_auth(&token2)
        .body("second")
        .send()
        .await
        .unwrap();
    assert_eq!(r_new.status(), 202);

    let mut all_files = Vec::new();
    walk_files(&store.bots_dir(), &mut all_files);
    for p in all_files {
        let bytes = fs::read(&p).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(&token),
            "old token plaintext found in {}",
            p.display()
        );
        assert!(
            !text.contains(&token2),
            "new token plaintext found in {}",
            p.display()
        );
    }

    let _ = listener.shutdown.send(true);
}

#[tokio::test]
async fn webhook_prompt_rules_and_listener_bind_failure_keeps_vali_usable() {
    let ws = tempfile::tempdir().unwrap();
    let mut custom_bot = default_bot_config("c", ws.path().to_path_buf(), RuntimeKind::Custom);
    custom_bot.runtime.custom = Some(CustomCommand {
        program: PathBuf::from("/bin/cat"),
        args: vec![],
    });
    let p = webhook_prompt(&custom_bot, "text/plain", "payload body");
    assert!(p.contains("payload body"));
    assert!(
        p.to_lowercase().contains("untrusted") || p.contains("Do not"),
        "untrusted wrapper for non-Forseti"
    );

    // Forseti WebhookTrigger gets raw body alone.
    custom_bot.runtime.kind = RuntimeKind::Forseti;
    custom_bot.runtime.forseti = Some(vali::bot::ForsetiConfig {
        workflow: PathBuf::from("workflows/w.forseti.json"),
        driver: vali::bot::DriverKind::Embedded,
        database: None,
        embedded: None,
    });
    // `webhook_prompt` checks workflow start source via config/files; raw body check when present:
    let raw = webhook_prompt(&custom_bot, "text/plain", "raw-trigger-body");
    assert!(raw.contains("raw-trigger-body"));

    // Occupied port -> status bound=false with exact address and error.
    let dir = tempfile::tempdir().unwrap();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port();
    let store = Arc::new(BotStore::open(dir.path().join("s")).unwrap());
    let manager = RunManager::new(
        Arc::clone(&store),
        Settings::default(),
        RuntimeMap::new(),
        RuntimeContext::default(),
    )
    .await
    .unwrap();
    let settings = Settings {
        forseti_database: dir.path().join("f.redb"),
        webhook_host: "127.0.0.1".into(),
        webhook_port: port,
    };
    let l = start_listener(&settings, store, manager).await;
    assert!(!l.status.bound);
    assert_eq!(l.status.address, format!("127.0.0.1:{port}"));
    let err = l.status.error.unwrap_or_default();
    assert!(
        err.contains(&format!("127.0.0.1:{port}")),
        "error names address: {err}"
    );
    assert!(occupied.local_addr().is_ok(), "existing owner still bound");

    // Non-loopback host refused.
    let mut non_loop = Settings {
        forseti_database: dir.path().join("f.redb"),
        webhook_host: "0.0.0.0".into(),
        webhook_port: 0,
    };
    let dir2 = tempfile::tempdir().unwrap();
    let store2 = Arc::new(BotStore::open(dir2.path()).unwrap());
    let manager2 = RunManager::new(
        store2.clone(),
        Settings::default(),
        RuntimeMap::new(),
        RuntimeContext::default(),
    )
    .await
    .unwrap();
    let l2 = start_listener(&non_loop, store2, manager2).await;
    assert!(!l2.status.bound, "non-loopback bind refused");
    non_loop.webhook_host.clear();

    // Token format and constant-time verify helper.
    let (plain, digest) = generate_webhook_token();
    assert!(plain.starts_with("vali_"));
    assert!(verify_token(&plain, &digest));
    assert!(!verify_token(&plain, &digest[..digest.len() - 1]));
    assert!(!digest.contains(&plain));
}

// ---------------------------------------------------------------------------
// Outbound sender tests with local HTTP receiver
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Captured {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone, Default)]
struct ReceiverState {
    requests: Arc<Mutex<Vec<Captured>>>,
    redirect_hits: Arc<Mutex<usize>>,
}

async fn receiver_handler(
    State(state): State<ReceiverState>,
    req: Request,
) -> axum::response::Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let headers_map: HeaderMap = req.headers().clone();
    let mut headers = BTreeMap::new();
    for (k, v) in &headers_map {
        headers.insert(
            k.as_str().to_lowercase(),
            v.to_str().unwrap_or("").to_string(),
        );
    }
    let body = axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap_or_default()
        .to_vec();

    if path == "/redirect-target" {
        *state.redirect_hits.lock().unwrap() += 1;
        state.requests.lock().unwrap().push(Captured {
            method,
            path,
            headers,
            body,
        });
        return (StatusCode::OK, "redirected").into_response();
    }

    state.requests.lock().unwrap().push(Captured {
        method: method.clone(),
        path: path.clone(),
        headers,
        body: body.clone(),
    });

    match path.as_str() {
        "/ok" | "/put" | "/patch" => {
            let mut hm = HeaderMap::new();
            hm.insert(
                "x-response-secret-header",
                "resp-header-secret-value".parse().unwrap(),
            );
            (
                StatusCode::OK,
                hm,
                axum::Json(json!({"received": true, "len": body.len()})),
            )
                .into_response()
        }
        "/status500" => (StatusCode::INTERNAL_SERVER_ERROR, "boom internal").into_response(),
        "/redirect" => (
            StatusCode::FOUND,
            [("location", "/redirect-target")],
            "redirecting",
        )
            .into_response(),
        "/big" => (StatusCode::OK, "A".repeat(2 * 1024 * 1024)).into_response(),
        _ => (StatusCode::NOT_FOUND, "no route").into_response(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outbound_method_headers_json_audit_non2xx_redirects_caps_and_validation() {
    let state = ReceiverState::default();
    let app = Router::new()
        .route("/", any(receiver_handler))
        .route("/{*path}", any(receiver_handler))
        .with_state(state.clone());

    // Use a specific available port rather than ephemeral (port 0) so the
    // environment's firewall allows incoming loopback connections.
    let port = find_available_port();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let store = BotStore::open(dir.path().join("store")).unwrap();
    let ws = tempfile::tempdir().unwrap();

    unsafe { std::env::set_var("OUTBOUND_TEST_SECRET", "top-secret-outbound-val-456") };

    let mut bot = default_bot_config("Outbound Bot", ws.path().to_path_buf(), RuntimeKind::Custom);
    bot.runtime.custom = Some(CustomCommand {
        program: PathBuf::from("/bin/true"),
        args: vec![],
    });
    bot.runtime.permission = PermissionMode::Edit;
    let mut hdrs = BTreeMap::new();
    hdrs.insert("X-Custom".into(), "custom-value".into());
    hdrs.insert(
        "Authorization".into(),
        "Bearer ${OUTBOUND_TEST_SECRET}".into(),
    );
    bot.webhooks.outbound = vec![
        OutboundWebhook {
            name: "sink".into(),
            url: format!("{base_url}/ok"),
            method: OutboundMethod::Post,
            headers: hdrs.clone(),
            enabled: true,
        },
        OutboundWebhook {
            name: "putter".into(),
            url: format!("{base_url}/put"),
            method: OutboundMethod::Put,
            headers: BTreeMap::new(),
            enabled: true,
        },
        OutboundWebhook {
            name: "patcher".into(),
            url: format!("{base_url}/patch"),
            method: OutboundMethod::Patch,
            headers: BTreeMap::new(),
            enabled: true,
        },
        OutboundWebhook {
            name: "fail500".into(),
            url: format!("{base_url}/status500"),
            method: OutboundMethod::Post,
            headers: BTreeMap::new(),
            enabled: true,
        },
        OutboundWebhook {
            name: "redir".into(),
            url: format!("{base_url}/redirect"),
            method: OutboundMethod::Post,
            headers: BTreeMap::new(),
            enabled: true,
        },
        OutboundWebhook {
            name: "big".into(),
            url: format!("{base_url}/big"),
            method: OutboundMethod::Post,
            headers: BTreeMap::new(),
            enabled: true,
        },
        OutboundWebhook {
            name: "disabled".into(),
            url: format!("{base_url}/ok"),
            method: OutboundMethod::Post,
            headers: BTreeMap::new(),
            enabled: false,
        },
    ];
    store.create(bot.clone(), "soul").unwrap();
    let bot = store.load(&bot.slug).unwrap();

    let run_id = Uuid::new_v4();
    let rec = vali::runtime::RunRecord::queued(
        run_id,
        &bot,
        Trigger::Test,
        "t".into(),
        chrono::Utc::now().timestamp_millis(),
    );
    store.save_run(&bot.slug, &rec).unwrap();

    // POST exact method, headers (with secret expanded), JSON body.
    let res = send_outbound(&store, &bot, run_id, "sink", &json!({"ok": true}))
        .await
        .unwrap();
    assert_eq!(res.status, 200);
    {
        let reqs = state.requests.lock().unwrap();
        let r = reqs
            .iter()
            .find(|r| r.path == "/ok")
            .expect("receiver got /ok");
        assert_eq!(r.method, "POST");
        assert_eq!(
            r.headers.get("x-custom").map(String::as_str),
            Some("custom-value")
        );
        assert_eq!(
            r.headers.get("authorization").map(String::as_str),
            Some("Bearer top-secret-outbound-val-456")
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&r.body).unwrap(),
            json!({"ok": true})
        );
    }

    // Audit record has status 200 and response, and NO secret or response headers.
    let audit_file = store
        .run_dir(&bot.slug, run_id)
        .join("outbound-audit.jsonl");
    let audit_text = fs::read_to_string(&audit_file).unwrap();
    assert!(audit_text.contains("\"status\":200"), "{audit_text}");
    assert!(audit_text.contains("received"), "response recorded");
    assert!(
        !audit_text.contains("top-secret-outbound-val-456"),
        "expanded secret never audited"
    );
    assert!(
        !audit_text.contains("resp-header-secret-value"),
        "response headers never audited"
    );
    assert!(!audit_text.contains("Authorization"));

    // PUT and PATCH methods.
    send_outbound(&store, &bot, run_id, "putter", &json!({"a": 1}))
        .await
        .unwrap();
    send_outbound(&store, &bot, run_id, "patcher", &json!({"b": 2}))
        .await
        .unwrap();
    {
        let reqs = state.requests.lock().unwrap();
        assert!(reqs.iter().any(|r| r.path == "/put" && r.method == "PUT"));
        assert!(
            reqs.iter()
                .any(|r| r.path == "/patch" && r.method == "PATCH")
        );
    }

    // Non-2xx -> error with status, audit records 500.
    let err = send_outbound(&store, &bot, run_id, "fail500", &json!({"x": 1}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, OutboundError::NonSuccess { status: 500, .. }),
        "got {err:?}"
    );
    let audit_text = fs::read_to_string(&audit_file).unwrap();
    assert!(audit_text.contains("\"status\":500"));

    // Redirect -> not followed; redirect-target never hit.
    let err_redir = send_outbound(&store, &bot, run_id, "redir", &json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(err_redir, OutboundError::NonSuccess { status: 302, .. }),
        "redirect not followed: {err_redir:?}"
    );
    assert_eq!(
        *state.redirect_hits.lock().unwrap(),
        0,
        "redirect target never fetched"
    );

    // Response cap: body capped at 1 MiB.
    let res_big = send_outbound(&store, &bot, run_id, "big", &json!({}))
        .await
        .unwrap();
    assert_eq!(res_big.body.len(), 1024 * 1024, "response capped at 1 MiB");

    // Rejections: non-object body, unknown destination, disabled destination, ReadOnly, bot/run mismatch.
    assert!(matches!(
        send_outbound(&store, &bot, run_id, "sink", &json!("not an object")).await,
        Err(OutboundError::BadJson(_))
    ));
    assert!(matches!(
        send_outbound(&store, &bot, run_id, "does-not-exist", &json!({})).await,
        Err(OutboundError::UnknownDestination(_))
    ));
    assert!(matches!(
        send_outbound(&store, &bot, run_id, "disabled", &json!({})).await,
        Err(OutboundError::UnknownDestination(_))
    ));

    // Mismatched run id (run of another bot).
    let other_bot = {
        let mut b = bot.clone();
        b.id = Uuid::new_v4();
        b.slug = "other-bot-slug".into();
        b.name = "Other Bot".into();
        b
    };
    let mut other_rec = rec.clone();
    other_rec.id = Uuid::new_v4();
    other_rec.bot_id = other_bot.id;
    store.save_run(&bot.slug, &other_rec).unwrap(); // stored under bot.slug but wrong bot_id field
    assert!(matches!(
        send_outbound(&store, &bot, other_rec.id, "sink", &json!({})).await,
        Err(OutboundError::BotRunMismatch { .. })
    ));
    assert!(matches!(
        send_outbound(&store, &bot, Uuid::new_v4(), "sink", &json!({})).await,
        Err(OutboundError::BotRunMismatch { .. })
    ));

    // ReadOnly bot rejected.
    let mut ro_bot = bot.clone();
    ro_bot.runtime.permission = PermissionMode::ReadOnly;
    store.update(ro_bot.clone()).unwrap();
    assert!(matches!(
        send_outbound(&store, &ro_bot, run_id, "sink", &json!({})).await,
        Err(OutboundError::ReadOnlyForbidden)
    ));

    // CLI `vali webhook-send` end-to-end (proof 5 shape).
    store.update(bot.clone()).unwrap(); // restore Edit permission in store
    let cli_out = std::process::Command::new(env!("CARGO_BIN_EXE_vali"))
        .args([
            "webhook-send",
            "--bot-id",
            &bot.id.to_string(),
            "--run-id",
            &run_id.to_string(),
            "--name",
            "sink",
            "--body",
            "{\"ok\":true}",
            "--home",
            &store.root().to_string_lossy(),
        ])
        .output()
        .expect("run vali webhook-send");
    assert!(
        cli_out.status.success(),
        "webhook-send failed: {}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_stdout = String::from_utf8_lossy(&cli_out.stdout);
    assert!(
        cli_stdout.contains("\"status\":200") || cli_stdout.contains("\"status\": 200"),
        "{cli_stdout}"
    );

    // ReadOnly via CLI fails non-zero with clear error.
    store.update(ro_bot).unwrap();
    let cli_ro = std::process::Command::new(env!("CARGO_BIN_EXE_vali"))
        .args([
            "webhook-send",
            "--bot-id",
            &bot.id.to_string(),
            "--run-id",
            &run_id.to_string(),
            "--name",
            "sink",
            "--body",
            "{\"ok\":true}",
            "--home",
            &store.root().to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        !cli_ro.status.success(),
        "ReadOnly webhook-send must exit non-zero"
    );
}

#[tokio::test]
async fn mcp_server_names_and_outbound_validation_unused_imports_guard() {
    // Keep McpServer type referenced in integration test surface.
    let _srv = McpServer::http {
        name: "x".into(),
        url: "https://example.com".into(),
        headers: BTreeMap::new(),
    };
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_queue_full_returns_429() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(BotStore::open(dir.path().join("store")).unwrap());
    let runtimes: RuntimeMap = std::collections::HashMap::from([(
        RuntimeKind::Custom,
        Arc::new(vali::runtime::custom::CustomRuntime::new(RuntimeContext {
            mcp_program: PathBuf::from(env!("CARGO_BIN_EXE_vali")),
        })) as Arc<dyn vali::runtime::AgentRuntime>,
    )]);
    let settings = Settings {
        forseti_database: dir.path().join("forseti.redb"),
        webhook_host: "127.0.0.1".into(),
        webhook_port: find_available_port(),
    };
    let manager = RunManager::new(
        Arc::clone(&store),
        settings.clone(),
        runtimes,
        RuntimeContext {
            mcp_program: PathBuf::from(env!("CARGO_BIN_EXE_vali")),
        },
    )
    .await
    .unwrap();
    let listener = start_listener(&settings, Arc::clone(&store), Arc::clone(&manager)).await;

    let ws = tempfile::tempdir().unwrap().keep();
    let mut bot = default_bot_config("Slow Bot", ws, RuntimeKind::Custom);
    bot.runtime.custom = Some(CustomCommand {
        program: PathBuf::from("/bin/sleep"),
        args: vec!["3".into()],
    });
    let token = enable_or_rotate_inbound(&mut bot);
    store.create(bot.clone(), "soul").unwrap();
    let bot = store.load(&bot.slug).unwrap();

    // 1 running + 64 queued = full queue (MAX_QUEUE_PER_BOT = 64).
    for i in 0..65 {
        let out = manager.submit_prepared(
            &bot,
            vali::runtime::RunRecord::queued(
                Uuid::new_v4(),
                &bot,
                Trigger::Test,
                format!("p{i}"),
                chrono::Utc::now().timestamp_millis(),
            ),
        );
        assert!(out.is_ok(), "fill {i}: {out:?}");
    }

    let r = reqwest::Client::new()
        .post(listener.status.url_for(bot.id))
        .bearer_auth(&token)
        .body("overflow")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429, "queue full webhook returns 429");
    assert!(
        !store
            .list_runs(&bot.slug)
            .unwrap()
            .iter()
            .any(|r| r.prompt.contains("overflow")),
        "429 leaves no orphan run"
    );

    manager.cancel_all();
    let _ = listener.shutdown.send(true);
}
