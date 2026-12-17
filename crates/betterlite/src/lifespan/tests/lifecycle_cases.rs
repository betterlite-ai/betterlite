use rust_decimal::Decimal;

use super::fakes::StartupStep;
use crate::lifespan::LifespanError;
use crate::lifespan::ports::ServeError;
use crate::lifespan::ports::shutdown_step::ShutdownStep;

use super::{
    Answer, Harness, Langfuse, TRACING_CONFIG, assert_entries, base_harness, called, capture_logs,
    database_harness, no_database_harness, position,
};

const DATABASE_SEQUENCE: &[&str] = &[
    "apply_verbose_levels None",
    "database_setup",
    "step Migrations",
    "password_migration",
    "agent_grant_migration",
    "select_usage_redis",
    "startup_event",
    "jwt_auth memory=60.0 redis=None",
    "step PromptInjection",
    "step BackgroundJobs",
    "step DefaultTeamBudgets",
    "step UiSettings",
    "step BackgroundHealthChecks",
    "step AdaptiveRouterFlusher",
    "model_info_refresh",
    "step RoiScheduledSync",
    "serve 127.0.0.1:4000 models=0 azure=None",
    "step RemoveModelInfoJob",
    "step PauseScheduledJobs",
    "step StartShutdown",
    "step WaitForDrain",
    "step StopTokenRefresh",
    "step StopHealthWatchdog",
    "step StopViewSetup",
    "step DrainSpendProducer",
    "step StopInFlightJobs",
    "step FlushSpendCounters",
    "step DrainSpendLogs",
    "step StopConfigSync",
    "step StopAuthInvalidation",
    "step DeregisterHeartbeat",
    "step FlushGatewayRequests",
    "step DisconnectDatabase",
    "step DrainPostCallRedisBatches",
    "step DisconnectResponseCache",
    "step CloseJwtHandler",
    "step CloseWriterClient",
    "step BillingMetricsShutdown",
    "flush_langfuse",
];

const NO_DATABASE_SEQUENCE: &[&str] = &[
    "apply_verbose_levels None",
    "select_usage_redis",
    "startup_event",
    "jwt_auth memory=60.0 redis=None",
    "step PromptInjection",
    "step BackgroundHealthChecks",
    "step AdaptiveRouterFlusher",
    "model_info_refresh",
    "serve 127.0.0.1:4000 models=0 azure=None",
    "step PauseScheduledJobs",
    "step StartShutdown",
    "step WaitForDrain",
    "step DrainSpendProducer",
    "step StopConfigSync",
    "step StopAuthInvalidation",
    "step DrainPostCallRedisBatches",
    "step DisconnectResponseCache",
    "step CloseJwtHandler",
    "step CloseWriterClient",
    "step BillingMetricsShutdown",
    "flush_langfuse",
];

#[tokio::test]
async fn startup_and_shutdown_run_in_litellm_order_with_a_database() {
    let outcome = database_harness().run().await;
    assert_entries(&outcome, DATABASE_SEQUENCE);
    outcome.result.unwrap();
}

#[tokio::test]
async fn startup_and_shutdown_skip_database_steps_without_database_url() {
    let outcome = no_database_harness().run().await;
    assert_entries(&outcome, NO_DATABASE_SEQUENCE);
    outcome.result.unwrap();
}

#[tokio::test]
async fn a_database_that_fails_to_connect_uses_the_no_database_steps() {
    let mut harness = base_harness();
    harness.startup.database = Answer::No;
    harness
        .environment
        .insert("DATABASE_URL".to_owned(), "postgres://example".to_owned());
    let outcome = harness.run().await;
    assert!(called(&outcome, "database_setup"));
    assert!(!called(&outcome, "step BackgroundJobs"));
    assert!(!called(&outcome, "step StopTokenRefresh"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn proxy_budget_seeding_needs_a_database_and_a_positive_budget() {
    let mut seeded = database_harness();
    seeded.startup.budget = Decimal::from(10_i32);
    let with_budget = seeded.run().await;
    assert!(called(&with_budget, "step ProxyBudget"));
    assert!(called(&with_budget, "step WarmSpend"));
    let mut zero = database_harness();
    zero.startup.budget = Decimal::ZERO;
    let without_budget = zero.run().await;
    assert!(!called(&without_budget, "step ProxyBudget"));
    let mut unbudgeted = no_database_harness();
    unbudgeted.startup.budget = Decimal::from(10_i32);
    let without_database = unbudgeted.run().await;
    assert!(!called(&without_database, "step ProxyBudget"));
    assert!(!called(&without_database, "step WarmSpend"));
}

#[tokio::test]
async fn tracing_session_starts_after_model_info_and_closes_after_langfuse() {
    let mut harness = Harness::new(TRACING_CONFIG);
    harness.startup.tracing = Answer::Yes;
    let outcome = harness.run().await;
    let entries = &outcome.entries;
    assert!(position(entries, "model_info_refresh") < position(entries, "start_tracing"));
    assert!(position(entries, "flush_langfuse") < position(entries, "tracing_close"));
    assert_eq!(entries.last().map(String::as_str), Some("tracing_close"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn a_failed_tracing_close_fails_shutdown() {
    let mut harness = Harness::new(TRACING_CONFIG);
    harness.startup.tracing = Answer::Yes;
    harness.startup.tracing_close = Answer::No;
    let outcome = harness.run().await;
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::Step(_)));
    assert!(error.to_string().contains("tracing close failed"));
}

#[tokio::test]
async fn a_tolerated_shutdown_failure_is_logged_and_shutdown_continues() {
    let (logs, _guard) = capture_logs();
    let harness = database_harness();
    *harness.shutdown.failure.lock().unwrap() = Some(ShutdownStep::FlushSpendCounters);
    let outcome = harness.run().await;
    let entries = &outcome.entries;
    assert!(
        position(entries, "step FlushSpendCounters") < position(entries, "step DrainSpendLogs")
    );
    assert!(position(entries, "step DrainSpendLogs") < position(entries, "flush_langfuse"));
    assert!(
        logs.contents().contains(
            "Error flushing spend counters on shutdown: shutdown step failed: step failed"
        )
    );
    outcome.result.unwrap();
}

#[tokio::test]
async fn a_fatal_shutdown_step_stops_the_sequence_but_closes_tracing() {
    let mut harness = Harness::new(TRACING_CONFIG);
    harness.startup.model_info = Answer::Yes;
    harness.startup.tracing = Answer::Yes;
    *harness.shutdown.failure.lock().unwrap() = Some(ShutdownStep::StopConfigSync);
    let outcome = harness.run().await;
    assert!(!called(&outcome, "step StopAuthInvalidation"));
    assert!(!called(&outcome, "flush_langfuse"));
    assert!(called(&outcome, "tracing_close"));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::Step(_)));
    assert!(error.to_string().contains("shutdown step failed"));
}

#[tokio::test]
async fn a_fatal_start_step_failure_still_stops_tracked_tasks() {
    let mut harness = Harness::new(TRACING_CONFIG);
    harness.startup.track_worker_task = true;
    harness.startup.tracing = Answer::Yes;
    *harness.shutdown.failure.lock().unwrap() = Some(ShutdownStep::StartShutdown);
    let outcome = harness.run().await;
    assert!(called(&outcome, "tracked_task_stopped"));
    assert!(
        position(&outcome.entries, "tracked_task_stopped")
            < position(&outcome.entries, "tracing_close")
    );
    assert!(!called(&outcome, "step WaitForDrain"));
    assert!(!called(&outcome, "step DrainPostCallRedisBatches"));
    assert!(called(&outcome, "tracing_close"));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::Step(_)));
    assert!(error.to_string().contains("shutdown step failed"));
}

#[tokio::test]
async fn a_serve_failure_wins_over_a_shutdown_failure() {
    let (logs, _guard) = capture_logs();
    let mut harness = Harness::new(TRACING_CONFIG);
    harness.startup.model_info = Answer::Yes;
    harness.startup.tracing = Answer::Yes;
    harness.startup.tracing_close = Answer::No;
    harness.serve.outcome = Answer::No;
    *harness.shutdown.failure.lock().unwrap() = Some(ShutdownStep::StopConfigSync);
    let outcome = harness.run().await;
    assert!(logs.contents().contains(
        "closing the agent tracing session failed after another shutdown error: tracing close failed: client stopped"
    ));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::Serve(ServeError::Random)));
}

#[tokio::test]
async fn a_startup_step_failure_skips_serving_and_shutdown() {
    let harness = base_harness();
    harness
        .startup
        .steps_that_fail
        .lock()
        .unwrap()
        .push(StartupStep::PromptInjection);
    let outcome = harness.run().await;
    assert!(!called(
        &outcome,
        "serve 127.0.0.1:4000 models=0 azure=None"
    ));
    assert!(!called(&outcome, "step PauseScheduledJobs"));
    assert!(!called(&outcome, "flush_langfuse"));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::Step(_)));
}

#[tokio::test]
async fn langfuse_flush_outcomes_are_logged() {
    let (logs, _guard) = capture_logs();
    let mut flushed = base_harness();
    flushed.shutdown.langfuse = Langfuse::Flushed;
    flushed.run().await.result.unwrap();
    let mut incomplete = base_harness();
    incomplete.shutdown.langfuse = Langfuse::Incomplete;
    incomplete.run().await.result.unwrap();
    let mut failed = base_harness();
    failed.shutdown.langfuse = Langfuse::Failed;
    failed.run().await.result.unwrap();
    let contents = logs.contents();
    assert!(contents.contains("Langfuse export channels flushed"));
    assert!(contents.contains("Langfuse shutdown flush incomplete"));
    assert!(contents.contains(
        "Error flushing Langfuse export channels on shutdown: langfuse failed: export channel closed"
    ));
}
