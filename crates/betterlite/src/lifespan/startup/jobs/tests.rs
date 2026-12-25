#![cfg(test)]

use crate::lifespan::tests::handoff_support::{
    Extra, HandoffSetup, PLAIN, address, count, start_handoff,
};

const REGISTER: &str = "step RegisterJobs";

fn position(entries: &[String], wanted: &str) -> usize {
    entries.iter().position(|entry| entry == wanted).unwrap()
}

#[tokio::test]
async fn handoff_jobs_register_once_after_the_deployment_sync_and_before_the_team_budgets() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let entries = handoff.entries();
    assert_eq!(count(&entries, REGISTER), 1);
    let registered = position(&entries, REGISTER);
    assert!(position(&entries, "step PromptInjection") < registered);
    assert!(registered < position(&entries, "step DefaultTeamBudgets"));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_jobs_hand_the_registration_the_instances_start_made() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let started = handoff.started();
    let sync = &started.model_sync;
    assert_eq!(
        handoff.pointer("register_jobs spend_lock"),
        address(&sync.spend_leases.manager)
    );
    assert_eq!(
        handoff.pointer("register_jobs gateway_requests"),
        address(&started.gateway_requests)
    );
    assert_eq!(
        handoff.pointer("register_jobs cleanup"),
        address(&sync.cleanup_job)
    );
    assert!(started.stop.heartbeat.is_some());
    assert!(started.stop.scheduler.is_some());
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_jobs_register_nothing_without_a_database() {
    let handoff = start_handoff(PLAIN).await;
    assert_eq!(count(&handoff.entries(), REGISTER), 0);
    assert!(handoff.started().stop.heartbeat.is_none());
    handoff.stop().await;
}
