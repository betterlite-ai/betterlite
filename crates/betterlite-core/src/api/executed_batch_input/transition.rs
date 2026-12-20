use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

pub const STALE_AFTER_SECONDS: i64 = 180;
pub const TERMINAL_STATUSES: [&str; 4] = ["completed", "failed", "cancelled", "expired"];
pub const STOP_STATUSES: [&str; 5] = ["completed", "failed", "cancelled", "expired", "cancelling"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchStatus {
    InProgress,
    Finalizing,
    Completed,
    Failed,
    Cancelling,
    Cancelled,
    Expired,
}

// _resolve_transition: a batch already cancelling keeps its cancelling state until it reaches a terminal one
#[must_use]
pub fn resolve_transition(current_status: &str, requested: BatchStatus) -> BatchStatus {
    if current_status != "cancelling" {
        return requested;
    }
    match requested {
        BatchStatus::Completed | BatchStatus::Expired => BatchStatus::Cancelled,
        BatchStatus::InProgress | BatchStatus::Finalizing => BatchStatus::Cancelling,
        BatchStatus::Failed | BatchStatus::Cancelling | BatchStatus::Cancelled => requested,
    }
}

// executed_batch_runner_lost: a terminal batch is never lost, and a live runner touches within 180 seconds
#[must_use]
pub fn runner_lost(status: &str, updated_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    if TERMINAL_STATUSES.contains(&status) {
        return false;
    }
    now.signed_duration_since(updated_at) > TimeDelta::seconds(STALE_AFTER_SECONDS)
}

#[async_trait]
pub trait BatchStatusLoader: Sync {
    async fn load_status(&self) -> Option<String>;
}

// _StopWatch: the first call always loads, later calls load only once the interval has fully elapsed
pub struct StopWatch {
    interval_seconds: f64,
    checked_at: f64,
    stopped: bool,
}

impl StopWatch {
    #[must_use]
    pub const fn new(interval_seconds: f64) -> Self {
        Self {
            interval_seconds,
            checked_at: f64::NEG_INFINITY,
            stopped: false,
        }
    }

    #[must_use]
    pub async fn stopped(&mut self, now: f64, loader: &dyn BatchStatusLoader) -> bool {
        if self.stopped {
            return true;
        }
        let elapsed = self.checked_at.mul_add(-1.0_f64, now);
        if elapsed < self.interval_seconds {
            return false;
        }
        self.checked_at = now;
        let status = loader.load_status().await;
        self.stopped = status.is_some_and(|value| STOP_STATUSES.contains(&value.as_str()));
        self.stopped
    }
}
