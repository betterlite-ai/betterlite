use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::gateway_request_tracking::gateway_request_redis::GATEWAY_REQUESTS_JOB_NAME;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::{
    ADD_DEPLOYMENT_JOB_ID, PERIODIC_RELOAD_JOB_ID, PROXY_WORKER_HEARTBEAT_JOB_ID,
    RELOAD_MCP_SERVERS_JOB_ID, RELOAD_SEARCH_TOOLS_JOB_ID, RESET_BUDGET_JOB_ID,
    UPDATE_DAILY_TAG_SPEND_JOB_ID, UPDATE_SPEND_JOB_ID,
};

use super::support::{
    assert_before, capture_logs, harness, harness_with, period, register, registered,
};

#[tokio::test(start_paused = true)]
async fn startup_registers_the_core_jobs_in_litellm_order() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    assert_before(
        &harness.events,
        "heartbeat:beat",
        "insert:proxy_worker_heartbeat_job",
    );
    assert_before(
        &harness.events,
        "insert:proxy_worker_heartbeat_job",
        "insert:reset_budget_job",
    );
    assert_before(
        &harness.events,
        "insert:reset_budget_job",
        "insert:update_spend_job",
    );
    assert_before(
        &harness.events,
        "insert:update_spend_job",
        "insert:update_daily_tag_spend_job",
    );
    assert_before(
        &harness.events,
        "insert:update_daily_tag_spend_job",
        "insert:update_gateway_requests_job",
    );
    assert_eq!(Some(597), period(&scheduler, RESET_BUDGET_JOB_ID));
    assert_eq!(Some(10), period(&scheduler, UPDATE_SPEND_JOB_ID));
    assert_eq!(Some(23), period(&scheduler, UPDATE_DAILY_TAG_SPEND_JOB_ID));
    assert_eq!(Some(10), period(&scheduler, GATEWAY_REQUESTS_JOB_NAME));
    assert_eq!(Some(60), period(&scheduler, PROXY_WORKER_HEARTBEAT_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn budget_interval_takes_the_minimum_with_the_lowest_draw() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(597), period(&scheduler, RESET_BUDGET_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn budget_interval_uses_every_second_up_to_the_configured_maximum() {
    let harness = harness();
    let scheduler = registered(&harness, u64::MAX).await;
    assert_eq!(Some(605), period(&scheduler, RESET_BUDGET_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn budget_interval_caps_the_offset_at_thirty_seconds() {
    let harness = harness_with(&[
        (
            "proxy_budget_rescheduler_min_time",
            JsonValue::from(100_i32),
        ),
        (
            "proxy_budget_rescheduler_max_time",
            JsonValue::from(200_i32),
        ),
    ]);
    let scheduler = registered(&harness, u64::MAX).await;
    assert_eq!(Some(130), period(&scheduler, RESET_BUDGET_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn budget_and_batch_interval_read_the_environment_when_the_setting_is_absent() {
    let mut harness = harness();
    harness.environment.insert(
        "PROXY_BUDGET_RESCHEDULER_MIN_TIME".to_owned(),
        "120".to_owned(),
    );
    harness.environment.insert(
        "PROXY_BUDGET_RESCHEDULER_MAX_TIME".to_owned(),
        "120".to_owned(),
    );
    harness
        .environment
        .insert("PROXY_BATCH_WRITE_AT".to_owned(), "20".to_owned());
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(120), period(&scheduler, RESET_BUDGET_JOB_ID));
    assert_eq!(Some(20), period(&scheduler, UPDATE_SPEND_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn a_setting_beats_the_environment_for_the_budget_interval() {
    let mut harness = harness_with(&[
        (
            "proxy_budget_rescheduler_min_time",
            JsonValue::from(300_i32),
        ),
        (
            "proxy_budget_rescheduler_max_time",
            JsonValue::from(300_i32),
        ),
    ]);
    harness.environment.insert(
        "PROXY_BUDGET_RESCHEDULER_MIN_TIME".to_owned(),
        "120".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(300), period(&scheduler, RESET_BUDGET_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn a_budget_maximum_below_the_minimum_is_refused_before_any_job() {
    let harness = harness_with(&[
        (
            "proxy_budget_rescheduler_min_time",
            JsonValue::from(700_i32),
        ),
        (
            "proxy_budget_rescheduler_max_time",
            JsonValue::from(600_i32),
        ),
    ]);
    let (scheduler, outcome) = register(&harness, 0).await;
    let Some(BackgroundJobError::BudgetRange { minimum, maximum }) = outcome.err() else {
        panic!("expected a budget range error");
    };
    assert_eq!((700, 600), (minimum, maximum));
    assert!(scheduler.specs.is_empty());
    assert_eq!(0, harness.heartbeat.beats.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn a_wrong_typed_budget_setting_names_the_key() {
    let harness = harness_with(&[("proxy_budget_rescheduler_min_time", JsonValue::from("597"))]);
    let (_, outcome) = register(&harness, 0).await;
    let Some(BackgroundJobError::InvalidSetting { name }) = outcome.err() else {
        panic!("expected an invalid setting error");
    };
    assert_eq!("proxy_budget_rescheduler_min_time", name);
}

#[tokio::test(start_paused = true)]
async fn a_negative_batch_interval_is_refused() {
    let harness = harness_with(&[("proxy_batch_write_at", JsonValue::from(-20_i32))]);
    let (_, outcome) = register(&harness, u64::MAX).await;
    let Some(BackgroundJobError::InvalidInterval { name, value }) = outcome.err() else {
        panic!("expected an invalid interval error");
    };
    assert_eq!("proxy_batch_write_at", name);
    assert_eq!(-15, value);
}

#[tokio::test(start_paused = true)]
async fn batch_interval_adds_at_most_five_seconds() {
    let harness = harness();
    let scheduler = registered(&harness, u64::MAX).await;
    assert_eq!(Some(15), period(&scheduler, UPDATE_SPEND_JOB_ID));
    assert_eq!(Some(34), period(&scheduler, UPDATE_DAILY_TAG_SPEND_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn daily_tag_interval_truncates_and_logs_the_ratio() {
    let harness = harness();
    let (logs, _guard) = capture_logs();
    // 2^63 as the draw: the budget offset is 4 and the batch offset 3, so the tag interval is int(13 * 2.3).
    let scheduler = registered(&harness, 0x8000_0000_0000_0000).await;
    assert_eq!(Some(13), period(&scheduler, UPDATE_SPEND_JOB_ID));
    assert_eq!(Some(29), period(&scheduler, UPDATE_DAILY_TAG_SPEND_JOB_ID));
    assert!(
        logs.contents()
            .contains("Tag spend update job scheduled at 29s interval (2.2x main job interval)")
    );
}

#[tokio::test(start_paused = true)]
async fn a_zero_batch_interval_logs_a_zero_ratio_instead_of_dividing_by_zero() {
    let harness = harness_with(&[("proxy_batch_write_at", JsonValue::from(0_i32))]);
    let (logs, _guard) = capture_logs();
    let scheduler = registered(&harness, 0).await;
    assert!(
        scheduler
            .inner
            .get_job(UPDATE_DAILY_TAG_SPEND_JOB_ID)
            .is_some()
    );
    assert!(
        logs.contents()
            .contains("Tag spend update job scheduled at 0s interval (0.0x main job interval)")
    );
}

#[tokio::test(start_paused = true)]
async fn disable_reset_budget_skips_the_reset_job() {
    let harness = harness_with(&[("disable_reset_budget", JsonValue::from(true))]);
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(RESET_BUDGET_JOB_ID).is_none());
    assert_eq!(None, harness.events.position("factory:budget_reset"));
    assert!(scheduler.inner.get_job(UPDATE_SPEND_JOB_ID).is_some());
}

#[tokio::test(start_paused = true)]
async fn a_wrong_typed_disable_reset_budget_names_the_key() {
    let harness = harness_with(&[("disable_reset_budget", JsonValue::from("yes"))]);
    let (_, outcome) = register(&harness, 0).await;
    let Some(BackgroundJobError::InvalidSetting { name }) = outcome.err() else {
        panic!("expected an invalid setting error");
    };
    assert_eq!("disable_reset_budget", name);
}

#[tokio::test(start_paused = true)]
async fn the_spend_logs_monitor_starts_unless_disabled() {
    let harness = harness();
    let _scheduler = registered(&harness, 0).await;
    assert!(harness.events.position("monitor:start").is_some());
}

#[tokio::test(start_paused = true)]
async fn disable_spend_logs_skips_the_monitor() {
    let harness = harness_with(&[("disable_spend_logs", JsonValue::from(true))]);
    let _scheduler = registered(&harness, 0).await;
    assert_eq!(None, harness.events.position("monitor:start"));
}

#[tokio::test(start_paused = true)]
async fn a_missing_monitor_is_not_an_error() {
    let mut harness = harness();
    harness.monitor_enabled = false;
    let _scheduler = registered(&harness, 0).await;
    assert_eq!(None, harness.events.position("monitor:start"));
}

#[tokio::test(start_paused = true)]
async fn the_heartbeat_beats_once_and_its_job_beats_again() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    assert_eq!(1, harness.heartbeat.beats.load(Ordering::SeqCst));
    let spec = &scheduler.specs[PROXY_WORKER_HEARTBEAT_JOB_ID];
    let run = Arc::clone(&spec.run);
    run().await;
    assert_eq!(2, harness.heartbeat.beats.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn the_gateway_job_flushes_the_shared_accumulator() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    let spec = &scheduler.specs[GATEWAY_REQUESTS_JOB_NAME];
    let run = Arc::clone(&spec.run);
    run().await;
    assert!(harness.events.position("gateway:flush:shared").is_some());
}

#[tokio::test(start_paused = true)]
async fn reload_jobs_run_without_store_model_in_db() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    assert_before(&harness.events, "insert:periodic_reload_job", "auth:start");
    assert_before(&harness.events, "auth:start", "db:init_mcp");
    assert_before(&harness.events, "db:init_mcp", "db:reload_search_tools");
    assert_before(
        &harness.events,
        "db:reload_search_tools",
        "insert:reload_search_tools_job",
    );
    assert_before(
        &harness.events,
        "insert:reload_search_tools_job",
        "insert:reload_mcp_servers_job",
    );
    assert_before(
        &harness.events,
        "insert:reload_mcp_servers_job",
        "tuning:enforce",
    );
    assert_eq!(Some(30), period(&scheduler, PERIODIC_RELOAD_JOB_ID));
    assert_eq!(Some(30), period(&scheduler, RELOAD_SEARCH_TOOLS_JOB_ID));
    assert_eq!(Some(30), period(&scheduler, RELOAD_MCP_SERVERS_JOB_ID));
    assert!(scheduler.inner.get_job(ADD_DEPLOYMENT_JOB_ID).is_none());
    assert_eq!(None, harness.events.position("deployment:add"));
}

#[tokio::test(start_paused = true)]
async fn store_model_in_db_adds_the_deployment_job_and_syncs_once() {
    let harness = harness_with(&[("store_model_in_db", JsonValue::from(true))]);
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(ADD_DEPLOYMENT_JOB_ID).is_some());
    assert_eq!(Some(30), period(&scheduler, ADD_DEPLOYMENT_JOB_ID));
    assert_before(
        &harness.events,
        "insert:add_deployment_job",
        "deployment:add",
    );
    assert_before(&harness.events, "deployment:add", "deployment:sync");
    assert_eq!(None, harness.events.position("db:init_mcp"));
    assert!(scheduler.inner.get_job(RELOAD_MCP_SERVERS_JOB_ID).is_none());
    let adds = harness
        .events
        .events()
        .iter()
        .filter(|event| *event == "deployment:add")
        .count();
    assert_eq!(1, adds);
}

#[tokio::test(start_paused = true)]
async fn store_model_in_db_comes_from_the_environment_flag() {
    let mut harness = harness();
    harness
        .environment
        .insert("STORE_MODEL_IN_DB".to_owned(), "true".to_owned());
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(ADD_DEPLOYMENT_JOB_ID).is_some());
    assert_eq!(None, harness.events.position("db:init_mcp"));
}

#[tokio::test(start_paused = true)]
async fn store_model_in_db_comes_from_the_database_row_with_its_log() {
    let harness = harness();
    harness
        .config_params
        .return_row(serde_json::from_str(r#"{"store_model_in_db": "true"}"#).unwrap());
    let (logs, _guard) = capture_logs();
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(ADD_DEPLOYMENT_JOB_ID).is_some());
    assert!(
        logs.contents()
            .contains("store_model_in_db=True loaded from DB, overriding config/env")
    );
}

#[tokio::test(start_paused = true)]
async fn store_model_in_db_comes_from_a_boolean_database_row() {
    let harness = harness();
    harness
        .config_params
        .return_row(serde_json::from_str(r#"{"store_model_in_db": true}"#).unwrap());
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(ADD_DEPLOYMENT_JOB_ID).is_some());
    assert!(harness.events.position("deployment:add").is_some());
    assert_eq!(None, harness.events.position("db:init_mcp"));
}

#[tokio::test(start_paused = true)]
async fn another_stored_value_leaves_store_model_in_db_off() {
    let harness = harness();
    harness
        .config_params
        .return_row(serde_json::from_str(r#"{"store_model_in_db": "yes"}"#).unwrap());
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(ADD_DEPLOYMENT_JOB_ID).is_none());
    assert!(
        scheduler
            .inner
            .get_job(RELOAD_SEARCH_TOOLS_JOB_ID)
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn a_database_read_error_leaves_store_model_in_db_off_and_logs_at_debug() {
    let harness = harness();
    harness.config_params.fail("connection reset");
    let (logs, _guard) = capture_logs();
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(ADD_DEPLOYMENT_JOB_ID).is_none());
    assert!(scheduler.inner.get_job(RELOAD_MCP_SERVERS_JOB_ID).is_some());
    assert!(
        logs.contents()
            .contains("Failed to check DB for store_model_in_db:")
    );
}

#[tokio::test(start_paused = true)]
async fn the_reload_interval_comes_from_the_setting() {
    let harness = harness_with(&[(
        "proxy_config_reload_interval_seconds",
        JsonValue::from(45_i32),
    )]);
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(45), period(&scheduler, PERIODIC_RELOAD_JOB_ID));
    assert_eq!(Some(45), period(&scheduler, RELOAD_SEARCH_TOOLS_JOB_ID));
    assert_eq!(Some(45), period(&scheduler, RELOAD_MCP_SERVERS_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn the_reload_interval_comes_from_the_environment() {
    let mut harness = harness();
    harness.environment.insert(
        "PROXY_CONFIG_RELOAD_INTERVAL_SECONDS".to_owned(),
        "50".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(50), period(&scheduler, PERIODIC_RELOAD_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn a_non_positive_reload_interval_warns_and_falls_back_to_thirty() {
    let harness = harness_with(&[(
        "proxy_config_reload_interval_seconds",
        JsonValue::from(0_i32),
    )]);
    let (logs, _guard) = capture_logs();
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(30), period(&scheduler, PERIODIC_RELOAD_JOB_ID));
    assert_eq!(Some(30), period(&scheduler, RELOAD_MCP_SERVERS_JOB_ID));
    assert!(logs.contents().contains(
        "proxy_config_reload_interval_seconds=0 must be a positive integer; falling back to 30s"
    ));
}

#[tokio::test(start_paused = true)]
async fn a_wrong_typed_reload_interval_warns_with_the_value_and_uses_thirty() {
    let harness = harness_with(&[(
        "proxy_config_reload_interval_seconds",
        JsonValue::from("abc"),
    )]);
    let (logs, _guard) = capture_logs();
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(30), period(&scheduler, PERIODIC_RELOAD_JOB_ID));
    assert!(logs.contents().contains(
        "proxy_config_reload_interval_seconds=abc must be a positive integer; falling back to 30s"
    ));
}

#[tokio::test(start_paused = true)]
async fn a_tuning_error_stops_registration_before_alerting_and_start() {
    let harness = harness();
    harness.tuning.fail();
    let (scheduler, outcome) = register(&harness, 0).await;
    assert!(matches!(outcome, Err(BackgroundJobError::Tuning(_))));
    assert_eq!(None, harness.events.position("start"));
    assert_eq!(
        None,
        harness.events.position("spawn:weekly_spend_report_job")
    );
    assert!(scheduler.inner.get_job(PERIODIC_RELOAD_JOB_ID).is_some());
}
