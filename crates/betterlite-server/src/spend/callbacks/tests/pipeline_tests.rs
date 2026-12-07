#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::spend_storage::SpendUpdates;
use betterlite_core::cost::batch_status::RequestCounts;
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::request_batch::batches::RequestRedisBatches;
use betterlite_server_guardrails::failure_hook::ports::CallInfo;
use betterlite_server_guardrails::failure_hook::ports::Clock as FailureClock;
use chrono::{DateTime, FixedOffset, Utc};
use rust_decimal::Decimal;
use serde_json::Number;
use tokio_util::task::TaskTracker;

use super::super::facts::Facts;
use super::super::ports::{SpendCacheUpdates as _, WorkerCacheUpdates};
use super::super::response::{BatchFields, CallbackResponse, classify};
use super::super::tracker::track_success;
use super::{
    FakeDeployments, FakeIdentity, Recorder, call, call_with_metadata, cost, failed_messages,
    harness, harness_with, interaction, internal_metadata, realtime_call, set_debug_info, settings,
    tool_calling_response,
};
use crate::spend_cache_update::alerts::SpendBudgetAlerts;
use crate::spend_cache_update::cache::{ArmedSpendRead, SpendCache};
use crate::spend_cache_update::{SpendCacheUpdateError, UpdateInput};

#[test]
fn classify_reads_the_batch_fields_and_request_counts() {
    let body: Json = serde_json::from_str(
        r#"{"status":"in_progress","output_file_id":"file-1","request_counts":{"total":10,"completed":2}}"#,
    )
    .expect("the batch body");
    let classified = classify("aretrieve_batch", Some(&body));
    let batch = classified.batch_status().expect("a batch status");
    assert_eq!(batch.status, "in_progress");
    assert_eq!(batch.output_file_id, Some("file-1"));
    assert_eq!(
        batch.request_counts,
        Some(RequestCounts {
            total: 10,
            completed: 2,
        })
    );
    assert!(classified.body().is_none());
}

#[test]
fn only_a_mapping_response_carries_a_body() {
    let mut fields = JsonObject::new();
    fields.insert("id".to_owned(), Json::Text("resp-1".to_owned()));
    let mapping = CallbackResponse::Mapping(fields.clone());
    assert_eq!(mapping.body(), Some(&fields));
    assert!(CallbackResponse::Absent.body().is_none());
    assert!(CallbackResponse::Other.body().is_none());
    assert!(interaction("in_progress", Some("int-1")).body().is_none());
    let batch = CallbackResponse::Batch(BatchFields {
        status: Some("in_progress".to_owned()),
        output_file_id: None,
        request_counts: None,
    });
    assert!(batch.body().is_none());
}

fn served_deployments() -> Arc<dyn ServedDeployments> {
    let mut model_info = JsonObject::new();
    model_info.insert(
        "access_groups".to_owned(),
        Json::List(vec![Json::Text("group-a".to_owned())]),
    );
    Arc::new(FakeDeployments { model_info })
}

fn facts_standard() -> JsonObject {
    let mut standard = JsonObject::new();
    standard.insert("response_cost".to_owned(), cost(2.5));
    standard.insert("model_id".to_owned(), Json::Text("deployment-1".to_owned()));
    standard.insert(
        "request_model_access_groups".to_owned(),
        Json::List(vec![
            Json::Text("group-a".to_owned()),
            Json::Text("group-b".to_owned()),
        ]),
    );
    standard
}

#[test]
fn facts_read_takes_the_token_and_debits_from_the_served_deployment() {
    let harness = harness_with(true, settings(), None, Some(served_deployments()));
    let mut kwargs = JsonObject::new();
    kwargs.insert(
        "standard_logging_object".to_owned(),
        Json::Object(facts_standard()),
    );
    let mut metadata = internal_metadata();
    metadata.insert(
        "user_api_key_alias".to_owned(),
        Json::Text("alias-1".to_owned()),
    );
    let facts =
        Facts::read(&kwargs, &metadata, Some("eu1"), harness.tracker.as_ref()).expect("the facts");
    assert_eq!(facts.token, Some("hashed-key"));
    assert_eq!(facts.response_cost, Some(Decimal::new(25, 1)));
    assert_eq!(facts.user_id, Some("u1"));
    assert_eq!(facts.groups, vec!["group-a".to_owned()]);
}

#[tokio::test]
async fn enrichment_fills_a_missing_user_id_from_the_key_owner() {
    let mut internal = internal_metadata();
    internal.shift_remove("user_api_key_user_id");
    let fake = Arc::new(FakeIdentity {
        recorder: Recorder::default(),
    });
    let harness = harness_with(true, settings(), Some(Arc::clone(&fake)), None);
    track_success(
        &harness.tracker,
        call_with_metadata(internal, cost(2.5), "acompletion", CallbackResponse::Absent),
    )
    .await;
    assert_eq!(
        fake.recorder.names(),
        vec![
            "key_facts:hashed-key".to_owned(),
            "team_alias:t1".to_owned(),
        ]
    );
    let checked = {
        let inputs = harness
            .updates
            .inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let input = inputs.first().expect("one cache update");
        assert_eq!(input.user_id.as_deref(), Some("owner-1"));
        inputs.len()
    };
    assert_eq!(checked, 1);
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn a_present_user_id_skips_the_identity_lookup() {
    let fake = Arc::new(FakeIdentity {
        recorder: Recorder::default(),
    });
    let harness = harness_with(true, settings(), Some(Arc::clone(&fake)), None);
    track_success(
        &harness.tracker,
        call(cost(2.5), "acompletion", CallbackResponse::Absent),
    )
    .await;
    assert!(fake.recorder.names().is_empty());
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn the_success_callback_hands_the_invoked_tool_names_to_the_writer() {
    let harness = harness(true);
    let mut success = call(cost(2.5), "acompletion", tool_calling_response());
    success.kwargs.insert(
        "realtime_tool_calls".to_owned(),
        Json::List(vec![realtime_call("speak")]),
    );
    track_success(&harness.tracker, success).await;
    let written = harness
        .names
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("one write");
    assert_eq!(written.0, vec!["lookup".to_owned()]);
    assert_eq!(written.1, vec!["speak".to_owned()]);
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn a_malformed_realtime_entry_is_skipped_and_the_valid_call_is_named() {
    let harness = harness(true);
    let mut success = call(cost(2.5), "acompletion", CallbackResponse::Absent);
    success.kwargs.insert(
        "realtime_tool_calls".to_owned(),
        Json::List(vec![
            Json::Number(Number::from(1_u64)),
            realtime_call("speak"),
        ]),
    );
    track_success(&harness.tracker, success).await;
    let written = harness
        .names
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("one write");
    assert!(written.0.is_empty());
    assert_eq!(written.1, vec!["speak".to_owned()]);
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn an_absent_response_and_a_non_list_realtime_value_send_no_names() {
    let harness = harness(true);
    let mut success = call(cost(2.5), "acompletion", CallbackResponse::Absent);
    success.kwargs.insert(
        "realtime_tool_calls".to_owned(),
        Json::Text("none".to_owned()),
    );
    track_success(&harness.tracker, success).await;
    let written = harness
        .names
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("one write");
    assert!(written.0.is_empty());
    assert!(written.1.is_empty());
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn a_batch_retrieve_keeps_the_captured_identity() {
    let mut internal = internal_metadata();
    internal.shift_remove("user_api_key_user_id");
    let fake = Arc::new(FakeIdentity {
        recorder: Recorder::default(),
    });
    let harness = harness_with(true, settings(), Some(Arc::clone(&fake)), None);
    track_success(
        &harness.tracker,
        call_with_metadata(
            internal,
            cost(2.5),
            "aretrieve_batch",
            CallbackResponse::Absent,
        ),
    )
    .await;
    assert_eq!(fake.recorder.names(), vec!["team_alias:t1".to_owned()]);
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn truthy_debug_information_reaches_the_failure_alert() {
    let harness = harness(true);
    let mut success = call(Json::Null, "acompletion", CallbackResponse::Absent);
    set_debug_info(&mut success, Json::Text("debug-detail".to_owned()));
    track_success(&harness.tracker, success).await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert!(
        failed_messages(&harness)
            .iter()
            .any(|message| message.contains("Debug info - \"debug-detail\""))
    );
}

#[tokio::test]
async fn falsy_debug_information_falls_back_to_the_missing_note() {
    let harness = harness(true);
    let mut success = call(Json::Null, "acompletion", CallbackResponse::Absent);
    set_debug_info(&mut success, Json::Number(Number::from(0_u64)));
    track_success(&harness.tracker, success).await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert!(
        failed_messages(&harness)
            .iter()
            .any(|message| message.contains(
                "Debug info - response_cost_failure_debug_info is None in standard_logging_object"
            ))
    );
}

#[tokio::test]
async fn disabled_spend_updates_release_without_a_charge() {
    let mut disabled = settings();
    disabled.spend_updates = SpendUpdates::Disabled;
    let harness = harness_with(true, disabled, None, None);
    track_success(
        &harness.tracker,
        call(cost(2.5), "acompletion", CallbackResponse::Absent),
    )
    .await;
    assert_eq!(harness.recorder.names(), vec!["release".to_owned()]);
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn an_unbilled_interaction_releases_when_polling_is_disabled() {
    let mut disabled = settings();
    disabled.polling.enabled = false;
    let harness = harness_with(true, disabled, None, None);
    track_success(
        &harness.tracker,
        call(
            Json::Null,
            "acreate_interaction",
            interaction("queued", Some("int-1")),
        ),
    )
    .await;
    assert_eq!(harness.recorder.names(), vec!["release".to_owned()]);
    harness.tasks.close();
    harness.tasks.wait().await;
}

struct RecordingCache {
    reads: Arc<Mutex<usize>>,
}

#[async_trait]
impl SpendCache for RecordingCache {
    fn management_ttl(&self) -> f64 {
        60.0
    }

    fn declare(
        &self,
        _keys: &[String],
        _batches: &RequestRedisBatches,
    ) -> Result<Option<ArmedSpendRead>, SpendCacheUpdateError> {
        Ok(None)
    }

    async fn read(
        &self,
        keys: &[String],
        _local_only: bool,
    ) -> Result<Vec<Option<Json>>, SpendCacheUpdateError> {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        *reads = reads.saturating_add(1);
        drop(reads);
        Ok(vec![None; keys.len()])
    }

    async fn resolve(
        &self,
        _armed: ArmedSpendRead,
    ) -> Result<Vec<Option<Json>>, SpendCacheUpdateError> {
        Ok(Vec::new())
    }

    async fn cached_key(&self, _key: &str) -> Option<Json> {
        None
    }

    async fn write(&self, _entries: &[(String, Json)], _ttl: f64, _local_only: bool) {}
}

struct NoAlerts;

#[async_trait]
impl SpendBudgetAlerts for NoAlerts {
    async fn projected_limit_exceeded(&self, _info: CallInfo) {}
}

struct TestFailureClock;

impl FailureClock for TestFailureClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

#[tokio::test]
async fn worker_cache_updates_run_the_update_on_its_tracker() {
    let reads = Arc::new(Mutex::new(0_usize));
    let cache: Arc<dyn SpendCache> = Arc::new(RecordingCache {
        reads: Arc::clone(&reads),
    });
    let tasks = TaskTracker::new();
    let updates = WorkerCacheUpdates {
        cache,
        alerts: Arc::new(NoAlerts),
        tasks: tasks.clone(),
        clock: Arc::new(TestFailureClock),
    };
    updates.submit(UpdateInput {
        token: Some("hashed-key".to_owned()),
        user_id: Some("u1".to_owned()),
        end_user_id: None,
        team_id: None,
        response_cost: Some(Decimal::new(25, 1)),
        span: None,
        tags: None,
    });
    tasks.close();
    tasks.wait().await;
    assert_eq!(
        *reads.lock().unwrap_or_else(PoisonError::into_inner),
        1_usize
    );
}
