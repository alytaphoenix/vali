//! Scheduler cron parsing, catch-up, no-backfill, persistence, and SkippedBusy.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Local};
use uuid::Uuid;
use vali::bot::{
    BotConfig, CustomCommand, PermissionMode, RuntimeConfig, RuntimeKind, WebhookConfig,
};
use vali::config::Settings;
use vali::runtime::{
    RunManager, RunStatus, RuntimeContext, RuntimeMap, SubmitOutcome, SubmitRequest, Trigger,
};
use vali::scheduler::{Scheduler, next_run_at_after, parse_cron};
use vali::store::BotStore;

fn slow_bot(name: &str, ws: PathBuf) -> BotConfig {
    BotConfig {
        version: 1,
        id: Uuid::new_v4(),
        name: name.to_string(),
        slug: format!(
            "{}-{}",
            name.to_ascii_lowercase(),
            &Uuid::new_v4().simple().to_string()[..6]
        ),
        workspace: ws,
        runtime: RuntimeConfig {
            kind: RuntimeKind::Custom,
            model: None,
            permission: PermissionMode::ReadOnly,
            custom: Some(CustomCommand {
                program: PathBuf::from("/bin/sleep"),
                args: vec!["0.6".into()],
            }),
            forseti: None,
            mcp_servers: Vec::new(),
        },
        automations: Vec::new(),
        schedules_paused: false,
        webhooks: WebhookConfig::default(),
    }
}

async fn make_env(bot_cfg: BotConfig, root: &std::path::Path) -> (Arc<BotStore>, Arc<RunManager>) {
    let store = Arc::new(BotStore::open(root).unwrap());
    store.create(bot_cfg.clone(), "soul").unwrap();
    let runtimes: RuntimeMap = std::collections::HashMap::from([(
        RuntimeKind::Custom,
        Arc::new(vali::runtime::custom::CustomRuntime::new(RuntimeContext {
            mcp_program: PathBuf::from(env!("CARGO_BIN_EXE_vali")),
        })) as Arc<dyn vali::runtime::AgentRuntime>,
    )]);
    let settings = Settings {
        forseti_database: root.join("forseti.redb"),
        webhook_host: "127.0.0.1".into(),
        webhook_port: 0,
    };
    let manager = RunManager::new(
        Arc::clone(&store),
        settings,
        runtimes,
        RuntimeContext {
            mcp_program: PathBuf::from(env!("CARGO_BIN_EXE_vali")),
        },
    )
    .await
    .unwrap();
    (store, manager)
}

#[test]
fn cron_parsing_accepts_5_6_7_fields_and_rejects_others() {
    assert!(parse_cron("*/5 * * * *").is_ok(), "5-field accepted");
    assert!(parse_cron("0 */5 * * * *").is_ok(), "6-field accepted");
    assert!(parse_cron("0 */5 * * * * *").is_ok(), "7-field accepted");

    for bad in [
        "",
        "* *",
        "* * *",
        "* * * *",
        "* * * * * * * *",
        "99 * * * *",
        "not a cron",
    ] {
        assert!(parse_cron(bad).is_err(), "{bad:?} must be rejected");
    }
}

#[test]
fn next_run_at_is_strictly_after_now_and_local() {
    let now = Local::now();
    let next = next_run_at_after("*/5 * * * *", now).unwrap();
    assert!(next > now, "next occurrence strictly after now");
    // Seconds field is 0 for 5-field cron.
    assert_eq!(next.format("%S").to_string(), "00");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_automations_advance_without_runs_or_backfill() {
    let dir = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let mut bot = slow_bot("paused", ws.path().to_path_buf());
    let aid = Uuid::new_v4();
    bot.automations.push(vali::bot::Automation {
        id: aid,
        name: "tick".into(),
        prompt: "run me".into(),
        cron: "*/5 * * * *".into(),
        enabled: true,
        next_run_at: Local::now() - ChronoDuration::minutes(30),
        last_run_at: None,
    });
    bot.schedules_paused = true;

    let (store, manager) = make_env(bot.clone(), dir.path()).await;
    let scheduler = Scheduler::new(Arc::clone(&store), Arc::clone(&manager));

    let report = scheduler.startup_catch_up().unwrap();
    assert_eq!(report.advanced, 1, "paused next_run_at still advances");
    assert_eq!(report.queued, 0, "paused bots never queue");
    assert_eq!(report.skipped_busy, 0);

    // Persisted to bot.toml on disk.
    let persisted = store.load(&bot.slug).unwrap();
    assert!(persisted.automations[0].next_run_at > Local::now());
    assert!(
        persisted.automations[0].last_run_at.is_none(),
        "last_run_at untouched while paused"
    );
    assert!(
        store.list_runs(&bot.slug).unwrap().is_empty(),
        "no runs created while paused"
    );

    // Unpausing does NOT backfill skipped intervals because next_run_at already advanced.
    let mut unpaused = persisted.clone();
    unpaused.schedules_paused = false;
    store.update(unpaused).unwrap();
    let tick_report = scheduler.tick().unwrap();
    assert_eq!(
        tick_report.queued, 0,
        "unpausing must not backfill missed intervals"
    );
    assert!(store.list_runs(&bot.slug).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overdue_startup_catches_up_once_and_persists_next_time() {
    let dir = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let mut bot = slow_bot("catchup", ws.path().to_path_buf());
    let aid = Uuid::new_v4();
    bot.automations.push(vali::bot::Automation {
        id: aid,
        name: "catchup-auto".into(),
        prompt: "base prompt".into(),
        cron: "*/5 * * * *".into(),
        enabled: true,
        next_run_at: Local::now() - ChronoDuration::minutes(40),
        last_run_at: None,
    });

    let (store, manager) = make_env(bot.clone(), dir.path()).await;
    let scheduler = Scheduler::new(Arc::clone(&store), Arc::clone(&manager));
    let report = scheduler.startup_catch_up().unwrap();
    assert_eq!(report.queued, 1, "exactly one catch-up run queued");
    assert_eq!(report.advanced, 1);

    let persisted = store.load(&bot.slug).unwrap();
    assert!(
        persisted.automations[0].next_run_at > Local::now(),
        "next_run_at persisted as future"
    );
    assert!(
        persisted.automations[0].last_run_at.is_some(),
        "last_run_at set when queued"
    );

    let runs = store.list_runs(&bot.slug).unwrap();
    assert_eq!(
        runs.len(),
        1,
        "exactly one run record created despite multiple missed intervals"
    );
    assert_eq!(runs[0].trigger, Trigger::Schedule(aid));
    assert!(
        runs[0].prompt.contains("catchup-auto"),
        "automation name appended to prompt"
    );
    assert!(runs[0].prompt.contains("base prompt"));

    // Serialized run record matches on disk after completion.
    let finished = manager
        .wait_for_run(&bot, runs[0].id, Duration::from_secs(10))
        .await
        .expect("run completes");
    assert_eq!(
        finished.status,
        RunStatus::Completed,
        "sleep bot exits cleanly"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn at_most_one_queued_occurrence_per_automation_others_become_skipped_busy() {
    let dir = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let bot = slow_bot("dup-sched", ws.path().to_path_buf());
    let (store, manager) = make_env(bot.clone(), dir.path()).await;

    let aid = Uuid::new_v4();
    // First occurrence starts immediately.
    let first = manager
        .submit(SubmitRequest {
            bot: bot.clone(),
            trigger: Trigger::Schedule(aid),
            prompt: "first".into(),
            automation_id: Some(aid),
        })
        .unwrap();
    assert!(matches!(first, SubmitOutcome::Started(_)));

    // Second occurrence queues (at most one queued).
    let second = manager
        .submit(SubmitRequest {
            bot: bot.clone(),
            trigger: Trigger::Schedule(aid),
            prompt: "second".into(),
            automation_id: Some(aid),
        })
        .unwrap();
    assert!(matches!(second, SubmitOutcome::Queued(_)));

    // Third occurrence cannot queue -> SkippedBusy.
    let third = manager
        .submit(SubmitRequest {
            bot: bot.clone(),
            trigger: Trigger::Schedule(aid),
            prompt: "third".into(),
            automation_id: Some(aid),
        })
        .unwrap();
    match third {
        SubmitOutcome::SkippedBusy(rec) => {
            assert_eq!(rec.status, RunStatus::SkippedBusy);
            assert!(rec.started_at_ms.is_none(), "SkippedBusy has no start time");
            assert!(rec.finished_at_ms.is_some(), "SkippedBusy has finish time");
            assert_eq!(rec.prompt, "third");
            assert!(rec.error.is_none(), "SkippedBusy has no error");
        }
        other => panic!("expected SkippedBusy, got {other:?}"),
    }

    let persisted = store
        .list_runs(&bot.slug)
        .unwrap()
        .into_iter()
        .filter(|r| r.status == RunStatus::SkippedBusy)
        .count();
    assert_eq!(persisted, 1, "SkippedBusy persisted to disk");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_recovers_local_running_and_preserves_structured_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let bot = slow_bot("recovery", ws.path().to_path_buf());
    let store = Arc::new(BotStore::open(dir.path()).unwrap());
    store.create(bot.clone(), "soul").unwrap();

    let now = chrono::Utc::now().timestamp_millis();
    // Local Running record from a dead previous process.
    let mut running = vali::runtime::RunRecord::queued(
        Uuid::new_v4(),
        &bot,
        Trigger::HomeChat,
        "stale".into(),
        now,
    );
    running.status = RunStatus::Running;
    store.save_run(&bot.slug, &running).unwrap();

    // Structured CLI refusal NeedsYou — must survive restart.
    let mut refused = vali::runtime::RunRecord::queued(
        Uuid::new_v4(),
        &bot,
        Trigger::Test,
        "refused".into(),
        now,
    );
    refused.status = RunStatus::NeedsYou;
    refused.refusal_reason = Some("permission refused".into());
    store.save_run(&bot.slug, &refused).unwrap();

    // Local NeedsYou WITHOUT refusal_reason becomes Interrupted on startup.
    let mut local_ny = vali::runtime::RunRecord::queued(
        Uuid::new_v4(),
        &bot,
        Trigger::Test,
        "local ny".into(),
        now,
    );
    local_ny.status = RunStatus::NeedsYou;
    local_ny.refusal_reason = None;
    store.save_run(&bot.slug, &local_ny).unwrap();

    let runtimes = RuntimeMap::new();
    let manager = RunManager::new(
        Arc::clone(&store),
        Settings::default(),
        runtimes,
        RuntimeContext::default(),
    )
    .await
    .unwrap();

    let r_after = store.load_run(&bot.slug, running.id).unwrap().unwrap();
    assert_eq!(
        r_after.status,
        RunStatus::Interrupted,
        "Running -> Interrupted"
    );
    let ref_after = store.load_run(&bot.slug, refused.id).unwrap().unwrap();
    assert_eq!(
        ref_after.status,
        RunStatus::NeedsYou,
        "structured refusal stays NeedsYou"
    );
    assert_eq!(
        ref_after.refusal_reason.as_deref(),
        Some("permission refused")
    );
    let ny_after = store.load_run(&bot.slug, local_ny.id).unwrap().unwrap();
    assert_eq!(ny_after.status, RunStatus::Interrupted);

    // Dismiss clears refusal_reason and marks Failed with refusal as error.
    let dismissed = manager.dismiss_refusal(&bot, refused.id).unwrap();
    assert_eq!(dismissed.status, RunStatus::Failed);
    assert!(dismissed.refusal_reason.is_none());
    assert_eq!(dismissed.error.as_deref(), Some("permission refused"));
}
