use std::time::Duration;

use tokio::time::Instant;

use crate::lifespan::ports::AgentGrantMigration;
use crate::lifespan::startup::migrations;

use super::fakes::RecordingStartup;
use super::support::{empty_handle, no_agents};
use super::{GrantAnswer, Log, capture_logs, database_harness};

#[tokio::test(start_paused = true)]
async fn agent_grant_migration_retries_three_times_and_stops_when_clean() {
    let (logs, _guard) = capture_logs();
    let log = Log::default();
    let startup = RecordingStartup::new(&log);
    startup.grants.lock().unwrap().extend([
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 2,
            missed: 1,
        }),
        GrantAnswer::Failed,
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 0,
        }),
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 9,
        }),
    ]);
    migrations::run(&startup, &empty_handle(), no_agents()).await;
    let calls = log
        .entries()
        .iter()
        .filter(|entry| entry.as_str() == "agent_grant_migration")
        .count();
    assert_eq!(calls, 3);
    let contents = logs.contents();
    assert!(contents.contains("Rewrote 2 object_permission rows from legacy config agent ids"));
    assert!(contents.contains("attempt 1/3 left 1 rows unmigrated"));
    assert!(
        contents.contains("attempt 2/3 failed: agent_grant_migration failed: registry unavailable")
    );
}

#[tokio::test(start_paused = true)]
async fn agent_grant_migration_waits_five_seconds_between_attempts() {
    let log = Log::default();
    let startup = RecordingStartup::new(&log);
    startup.grants.lock().unwrap().extend([
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 1,
        }),
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 1,
        }),
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 1,
        }),
    ]);
    let started = Instant::now();
    migrations::run(&startup, &empty_handle(), no_agents()).await;
    assert_eq!(started.elapsed(), Duration::from_secs(10));
}

#[tokio::test]
async fn agent_grant_migration_stops_after_a_clean_first_attempt() {
    let (logs, _guard) = capture_logs();
    let harness = database_harness();
    harness
        .startup
        .grants
        .lock()
        .unwrap()
        .push_back(GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 0,
        }));
    let outcome = harness.run().await;
    let calls = outcome
        .entries
        .iter()
        .filter(|entry| entry.as_str() == "agent_grant_migration")
        .count();
    assert_eq!(calls, 1);
    assert!(!logs.contents().contains("Rewrote 0 object_permission rows"));
    outcome.result.unwrap();
}
