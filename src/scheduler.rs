//! Cron scheduling for bot automations.
//!
//! Accepts standard five-field expressions (seconds `0` prefixed) and the
//! six/seven-field forms supported by `cron::Schedule`. All evaluation happens
//! in `chrono::Local`; overdue schedules catch up once at startup, and paused
//! or disabled automations still advance `next_run_at` without backfilling.

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Local};
use cron::Schedule;
use tokio::sync::watch;

use crate::bot::Automation;
use crate::runtime::{RunManager, SubmitOutcome, SubmitRequest, Trigger};
use crate::store::BotStore;

/// Interval between scheduler ticks.
pub const TICK_MILLIS: u64 = 250;

/// Cron parsing errors.
#[derive(Debug, thiserror::Error)]
pub enum CronError {
    #[error("cron expression must have 5, 6, or 7 fields; got {0}")]
    FieldCount(usize),
    #[error("invalid cron expression: {0}")]
    Parse(String),
    #[error("cron expression has no upcoming occurrence")]
    NoUpcoming,
}

/// Parse a cron expression per plan §7.
pub fn parse_cron(expr: &str) -> Result<Schedule, CronError> {
    let trimmed = expr.trim();
    let fields = trimmed.split_whitespace().count();
    let normalized = match fields {
        5 => format!("0 {trimmed}"),
        6 | 7 => trimmed.to_string(),
        other => return Err(CronError::FieldCount(other)),
    };
    Schedule::from_str(&normalized).map_err(|e| CronError::Parse(e.to_string()))
}

/// Next occurrence strictly after `after`, evaluated in `Local`.
pub fn next_after(
    schedule: &Schedule,
    after: DateTime<Local>,
) -> Result<DateTime<Local>, CronError> {
    schedule
        .after(&after)
        .find(|t| *t > after)
        .ok_or(CronError::NoUpcoming)
}

/// Compute `next_run_at` strictly after `now` (used on create/edit).
pub fn next_run_at_after(
    cron_expr: &str,
    now: DateTime<Local>,
) -> Result<DateTime<Local>, CronError> {
    let schedule = parse_cron(cron_expr)?;
    next_after(&schedule, now)
}

/// Result of one scheduler pass (used for observability and tests).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerReport {
    pub advanced: usize,
    pub queued: usize,
    pub skipped_busy: usize,
}

/// The scheduler drives due automations against a `RunManager`.
pub struct Scheduler {
    store: Arc<BotStore>,
    manager: Arc<RunManager>,
}

impl Scheduler {
    pub fn new(store: Arc<BotStore>, manager: Arc<RunManager>) -> Self {
        Self { store, manager }
    }

    /// Startup catch-up: advance overdue `next_run_at`, persist, and fire once
    /// per enabled, unpaused overdue automation.
    pub fn startup_catch_up(&self) -> Result<SchedulerReport, crate::store::StoreError> {
        self.run_due(true)
    }

    /// One 250 ms tick.
    pub fn tick(&self) -> Result<SchedulerReport, crate::store::StoreError> {
        self.run_due(false)
    }

    /// Run the scheduler loop until cancelled.
    pub async fn run(self: Arc<Self>, mut cancel: watch::Receiver<bool>) {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(TICK_MILLIS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let this = Arc::clone(&self);
                    let _ = tokio::task::spawn_blocking(move || this.tick()).await;
                }
                _ = cancel.changed() => {
                    if *cancel.borrow() {
                        break;
                    }
                }
            }
        }
    }

    fn run_due(&self, startup: bool) -> Result<SchedulerReport, crate::store::StoreError> {
        let now = Local::now();
        let mut report = SchedulerReport::default();

        let bots = self.store.list_bots()?;
        for entry in bots {
            let Some(bot) = entry.config else { continue };
            let mut updated_bot = bot.clone();
            let mut changed = false;
            // Collect runs to submit AFTER persisting next_run_at.
            let mut to_submit: Vec<(Automation, DateTime<Local>)> = Vec::new();

            for automation in updated_bot.automations.iter_mut() {
                if automation.next_run_at > now {
                    continue;
                }
                let overdue_time = automation.next_run_at;
                let Ok(schedule) = parse_cron(&automation.cron) else {
                    continue;
                };
                let Ok(next_time) = next_after(&schedule, now) else {
                    continue;
                };
                automation.next_run_at = next_time;
                report.advanced += 1;
                changed = true;

                let may_run = !updated_bot.schedules_paused && automation.enabled;
                if may_run && (startup || automation.last_run_at.is_none_or(|last| last <= now)) {
                    to_submit.push((automation.clone(), overdue_time));
                }
            }

            if changed {
                // Persist next_run_at BEFORE enqueueing any runs.
                self.store.update(updated_bot.clone())?;
            }

            for (automation, scheduled_for) in to_submit {
                let prompt = format!(
                    "{}\n\n[Automation: {} | scheduled {}]",
                    automation.prompt,
                    automation.name,
                    scheduled_for.to_rfc3339()
                );
                let outcome = self.manager.submit(SubmitRequest {
                    bot: updated_bot.clone(),
                    trigger: Trigger::Schedule(automation.id),
                    prompt,
                    automation_id: Some(automation.id),
                });
                match outcome {
                    Ok(SubmitOutcome::Started(rec) | SubmitOutcome::Queued(rec)) => {
                        report.queued += 1;
                        let mut latest = self
                            .store
                            .load(&updated_bot.slug)
                            .unwrap_or_else(|_| updated_bot.clone());
                        if let Some(slot) = latest
                            .automations
                            .iter_mut()
                            .find(|a| a.id == automation.id)
                        {
                            slot.last_run_at = Some(chrono::Local::now());
                        }
                        self.store.update(latest)?;
                        // Persist which run recorded this firing via run record (already saved).
                        let _ = rec;
                    }
                    Ok(SubmitOutcome::SkippedBusy(_)) => {
                        report.skipped_busy += 1;
                    }
                    Err(crate::runtime::RunError::QueueFull(_)) => {
                        report.skipped_busy += 1;
                    }
                    Err(_) => {}
                }
            }
        }
        Ok(report)
    }
}
