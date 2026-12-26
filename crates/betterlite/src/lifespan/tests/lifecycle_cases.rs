use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::thread::Builder;
use std::time::Duration;

use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use tokio::time::timeout;

use super::fakes::StartupStep;
use super::handoff_support::{Extra, HandoffSetup, PLAIN, address, count, start_handoff};
use crate::lifespan::LifespanError;
use crate::lifespan::ports::ServeError;
use crate::lifespan::ports::shutdown_step::ShutdownStep;
use crate::lifespan::shutdown::{self, ShutdownInputs};
use crate::lifespan::startup;

use super::{
    Answer, Harness, Langfuse, TRACING_CONFIG, assert_entries, base_harness, called, capture_logs,
    database_harness, finish_run, no_database_harness, position,
};

const DATABASE_SEQUENCE: &[&str] = &[
    "apply_verbose_levels None",
    "start_audit",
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
    "step StopAudit",
    "audit_token_cancelled",
    "step StopTokenRefresh",
    "step StopHealthWatchdog",
    "step StopViewSetup",
    "step DrainSpendProducer",
    "step StopInFlightJobs",
    "step FlushSpendCounters",
    "step DrainSpendLogs",
    "step StopConfigSync",
    "step StopAuthInvalidation",
    "step JoinConfigWorkers",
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

const PLUGINS_CONFIG: &str = "general_settings:\n  master_key: sk-test\n  plugins:\n    - name: docs\n      url: \"http://plugin.test\"\n      plugin_key: os.environ/PLUGIN_KEY\n";
const BROKEN_PLUGIN_CONFIG: &str =
    "general_settings:\n  master_key: sk-test\n  plugins:\n    - name: broken\n";

const NO_DATABASE_SEQUENCE: &[&str] = &[
    "apply_verbose_levels None",
    "start_audit",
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
    "step StopAudit",
    "audit_token_cancelled",
    "step DrainSpendProducer",
    "step StopConfigSync",
    "step StopAuthInvalidation",
    "step JoinConfigWorkers",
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
async fn plugins_load_from_the_config_file() {
    let environment = [("PLUGIN_KEY", "resolved-plugin-key")];
    let handoff = start_handoff(HandoffSetup {
        config: PLUGINS_CONFIG,
        environment: &environment,
        ..PLAIN
    })
    .await;
    let started = handoff.started();
    {
        let plugins = started.plugins.plugins.read().unwrap();
        let docs = plugins.get("docs").expect("the docs plugin is registered");
        assert_eq!(docs.name, "docs");
        assert_eq!(docs.url, "http://plugin.test");
        let plugin_key = docs.plugin_key.as_ref().expect("the plugin key is set");
        assert_eq!(plugin_key.expose_secret(), "resolved-plugin-key");
    };
    handoff.stop().await;
}

#[tokio::test]
async fn plugins_refuse_an_invalid_entry() {
    let handoff = start_handoff(HandoffSetup {
        config: BROKEN_PLUGIN_CONFIG,
        extras: &[Extra::Tracked],
        ..PLAIN
    })
    .await;
    let error = handoff
        .startup
        .as_ref()
        .err()
        .expect("the invalid plugin refuses start");
    assert!(
        matches!(error, LifespanError::Step(step) if step.step == "register_plugins"),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("plugin settings entry 0 is invalid"),
        "{error}"
    );
    let entries = handoff.entries();
    assert_eq!(count(&entries, "tracked_task_stopped"), 1);
    assert_eq!(count(&entries, "audit_token_cancelled"), 1);
    handoff.close().await;
}

#[tokio::test]
async fn stop_joins_a_tracked_config_thread() {
    let handoff = start_handoff(PLAIN).await;
    let workers = Arc::clone(&handoff.started().stop.config_workers);
    assert!(
        !workers.live.lock().unwrap().is_empty(),
        "startup config workers were tracked"
    );
    let finished = Arc::new(AtomicBool::new(false));
    let thread_finished = Arc::clone(&finished);
    let (release, released) = sync_channel(1);
    let handle = Builder::new()
        .name("tracked-config-thread".to_owned())
        .spawn(move || {
            let _released = released.recv();
            thread_finished.store(true, Ordering::SeqCst);
        })
        .unwrap();
    workers.live.lock().unwrap().push(handle);
    release.send(()).unwrap();
    let entries = handoff.stop().await;
    assert!(finished.load(Ordering::SeqCst));
    assert!(workers.live.lock().unwrap().is_empty());
    assert_eq!(count(&entries, "step JoinConfigWorkers"), 1);
}

#[tokio::test]
async fn a_failed_config_worker_join_is_logged_and_shutdown_continues() {
    let (logs, _guard) = capture_logs();
    let harness = base_harness();
    *harness.shutdown.failure.lock().unwrap() = Some(ShutdownStep::JoinConfigWorkers);
    let outcome = harness.run().await;
    let entries = &outcome.entries;
    assert!(
        position(entries, "step JoinConfigWorkers")
            < position(entries, "step DrainPostCallRedisBatches")
    );
    assert!(logs.contents().contains(
        "Error joining the config overlay worker threads: shutdown step failed: step failed"
    ));
    outcome.result.unwrap();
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

#[tokio::test]
async fn audit_takes_the_started_values() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    assert_eq!(
        handoff.pointer("start_audit store_slot"),
        address(&started.store_slot)
    );
    assert_eq!(
        handoff.pointer("start_audit secrets"),
        address(&started.secrets)
    );
    assert_eq!(handoff.pointer("start_audit hooks"), handoff.input_hooks());
    assert_eq!(
        handoff.pointer("start_audit service"),
        address(&started.stop.audit)
    );
    handoff.stop().await;
}

#[tokio::test]
async fn audit_reaches_the_outputs() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let held = outputs
        .audit
        .get()
        .expect("the outputs carry the started audit service");
    assert!(Arc::ptr_eq(held, &started.stop.audit));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn audit_token_ends_with_health_cancel() {
    let outcome = timeout(Duration::from_secs(60), base_harness().run())
        .await
        .expect("the audit token ends with health_cancel");
    assert_eq!(count(&outcome.entries, "audit_token_cancelled"), 1);
    assert!(
        position(&outcome.entries, "audit_token_cancelled")
            > position(&outcome.entries, "step StopAudit")
    );
    outcome.result.unwrap();
}

#[tokio::test]
async fn audit_token_is_a_child_of_health_cancel() {
    let mut prepared = base_harness().prepare();
    let started = startup::start(&mut prepared.inputs).await.unwrap().started;
    let token = prepared
        .recording
        .audit_token
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    token.cancel();
    assert!(!started.stop.health_cancel.is_cancelled());
    let inputs = ShutdownInputs {
        steps: prepared.inputs.shutdown.as_ref(),
        python_hooks: prepared.inputs.python_hooks.as_ref(),
    };
    let result = shutdown::stop(inputs, started).await;
    finish_run(&prepared.recording, result).await.unwrap();
}

#[tokio::test]
async fn audit_drains_after_a_failed_start_step() {
    let harness = base_harness();
    *harness.shutdown.failure.lock().unwrap() = Some(ShutdownStep::StartShutdown);
    let outcome = harness.run().await;
    assert_eq!(count(&outcome.entries, "step StopAudit"), 1);
    assert_eq!(count(&outcome.entries, "audit_token_cancelled"), 1);
    assert!(
        position(&outcome.entries, "step StopAudit")
            < position(&outcome.entries, "audit_token_cancelled")
    );
    assert!(!called(&outcome, "step WaitForDrain"));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::Step(_)));
    assert!(error.to_string().contains("shutdown step failed"));
}

#[tokio::test]
async fn a_failed_start_step_still_joins_config_workers() {
    let harness = base_harness();
    *harness.shutdown.failure.lock().unwrap() = Some(ShutdownStep::StartShutdown);
    let outcome = harness.run().await;
    assert_eq!(count(&outcome.entries, "step JoinConfigWorkers"), 1);
    assert!(
        position(&outcome.entries, "step StopAudit")
            < position(&outcome.entries, "step JoinConfigWorkers")
    );
    assert!(!called(&outcome, "step DrainPostCallRedisBatches"));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::Step(_)));
    assert!(error.to_string().contains("shutdown step failed"));
}

#[tokio::test]
async fn audit_failure_still_stops_worker_tasks() {
    let harness = base_harness();
    *harness.shutdown.failure.lock().unwrap() = Some(ShutdownStep::StopAudit);
    let outcome = harness.run().await;
    assert_eq!(count(&outcome.entries, "step StopAudit"), 1);
    assert_eq!(count(&outcome.entries, "audit_token_cancelled"), 1);
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::Step(_)));
    assert!(error.to_string().contains("shutdown step failed"));
}
