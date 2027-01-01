#![cfg(test)]

use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::task::yield_now;
use tokio::time::advance;
use tokio_util::task::TaskTracker;

use super::Alerts;
use crate::app::callbacks::alerting::jobs::SpendReportTarget;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test(start_paused = true)]
async fn spend_reports_bound_pending_work_and_release_slots_at_the_deadline() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let actions = Alerts {
        reports: Arc::new(SpendReportTarget {
            logging: Arc::clone(&state.shared.proxy_logging),
            db: None,
        }),
        tasks: tasks.clone(),
        report_slots: Arc::new(Semaphore::new(2)),
    };
    actions.spawn_report(pending());
    assert_eq!(tasks.len(), 1);
    actions.spawn_report(pending());
    assert_eq!(tasks.len(), 2);
    actions.spawn_report(pending());
    assert_eq!(tasks.len(), 2);
    yield_now().await;
    advance(Duration::from_secs(29)).await;
    assert_eq!(tasks.len(), 2);
    advance(Duration::from_secs(1)).await;
    yield_now().await;
    assert_eq!(tasks.len(), 0);

    actions.spawn_report(pending());
    assert_eq!(tasks.len(), 1);
}
