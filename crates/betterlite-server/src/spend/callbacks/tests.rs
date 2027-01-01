#![cfg(test)]

use std::collections::BTreeSet;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::budget_counter::CounterEntityType;
use betterlite_auth::reservation_settlement::adjust::AdjustmentMode;
use betterlite_auth::reservation_settlement::counters::ScopeHold;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_settlement::reconcile::ReservationFinality;
use betterlite_auth::spend_increments::SpendIncrementInput;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::spend_storage::SpendUpdates;
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::spend_bodies::session::SpendTimestamp;
use betterlite_logging::spend_event::decode::decode_spend_event;
use betterlite_logging::spend_sanitize::SpendSanitizePolicy;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::NaiveDateTime;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use super::event::SuccessCall;
use super::logger::{run_spend_event, serialize_event};
use super::ports::{
    CallbackAlerts, CallbackCounters, CallbackSettings, CallbackSpend, CallbackSpendWrite,
    SpendCacheUpdates,
};
use super::response::CallbackResponse;
use super::tracker::{CostTracker, track_success};
use crate::alerting::budget_alerts::CustomerSpend;
use crate::app::spend::policy::event_policy;
use crate::app::spend::tests::secret_fixtures::PromptSource;
use crate::cache_settings_update::manager::{CacheParams, CacheReinit as _};
use crate::routes::tests::{empty_config, state_for};
use crate::spend::estimates::ports::SystemClock;
use crate::spend::failure::enrich::{FailureIdentityLookup, IdentityLookupError, KeyFacts};
use crate::spend::settlement::ports::{
    CounterBatchScope, ReservationSettlement, SpendCounterIncrement,
};
use crate::spend_cache_update::SpendCacheUpdateError;
use crate::spend_cache_update::UpdateInput;
use crate::spend_cache_update::cache::{ArmedSpendRead, SpendCache};
use betterlite_redis::request_batch::batches::RequestRedisBatches;
use betterlite_redis::request_batch::lock;

mod logger_tests;
mod pipeline_tests;

type Journal = Arc<Mutex<Vec<String>>>;
type WrittenNames = Arc<Mutex<Option<(Vec<String>, Vec<String>)>>>;

#[derive(Clone, Default)]
struct Recorder {
    events: Journal,
}

impl Recorder {
    fn push(&self, name: &str) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_owned());
    }

    fn names(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct FakeReservations {
    recorder: Recorder,
}

#[async_trait]
impl ReservationSettlement for FakeReservations {
    async fn reconcile(
        &self,
        _reservation: &ReservationHandle,
        _actual_cost: Decimal,
        _finality: ReservationFinality,
        _mode: AdjustmentMode,
    ) -> Result<(), SettlementError> {
        self.recorder.push("reconcile");
        Ok(())
    }

    async fn release(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        self.recorder.push("release");
        Ok(())
    }

    async fn invalidate(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        self.recorder.push("invalidate");
        Ok(())
    }
}

struct Hold;

impl ScopeHold for Hold {}

struct FakeBatch {
    recorder: Recorder,
}

impl CounterBatchScope for FakeBatch {
    fn open(&self, _counter_keys: &BTreeSet<String>) -> Box<dyn ScopeHold + Send + '_> {
        self.recorder.push("batch");
        Box::new(Hold)
    }
}

struct FakeCache;

#[async_trait]
impl SpendCache for FakeCache {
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

struct FakeWrite {
    charged: bool,
    recorder: Recorder,
    names: WrittenNames,
}

#[async_trait]
impl CallbackSpendWrite for FakeWrite {
    async fn write(&self, spend: &CallbackSpend<'_>) -> bool {
        self.recorder.push("write");
        assert_eq!(spend.response_cost, Decimal::new(25, 1));
        let written = (spend.response_names.to_vec(), spend.realtime_names.to_vec());
        *self.names.lock().unwrap_or_else(PoisonError::into_inner) = Some(written);
        self.charged
    }
}

struct FakeCounters {
    recorder: Recorder,
}

impl SpendCounterIncrement for FakeCounters {
    fn increment(
        &self,
        _input: &SpendIncrementInput<'_>,
    ) -> impl Future<Output = Result<(), SpendIncrementError>> + Send {
        self.recorder.push("counters");
        ready(Ok(()))
    }
}

struct FakeUpdates {
    recorder: Recorder,
    inputs: Arc<Mutex<Vec<UpdateInput>>>,
}

impl SpendCacheUpdates for FakeUpdates {
    fn submit(&self, input: UpdateInput) {
        self.inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(input);
        self.recorder.push("cache_update");
    }
}

struct FakeAlerts {
    recorder: Recorder,
    failed: Journal,
}

#[async_trait]
impl CallbackAlerts for FakeAlerts {
    async fn customer_spend(&self, spend: CustomerSpend<'_>) {
        assert_eq!(spend.end_user_id, Some("eu1"));
        self.recorder.push("alert");
    }

    async fn failed_tracking(&self, error_message: &str, _failing_model: &str) {
        self.failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(error_message.to_owned());
        self.recorder.push("failed_alert");
    }
}

struct FakeIdentity {
    recorder: Recorder,
}

#[async_trait]
impl FailureIdentityLookup for FakeIdentity {
    async fn key_facts(&self, hashed_token: &str) -> Result<KeyFacts, IdentityLookupError> {
        self.recorder.push(&format!("key_facts:{hashed_token}"));
        Ok(KeyFacts {
            key_alias: Some("alias-1".to_owned()),
            user_id: Some("owner-1".to_owned()),
            team_id: None,
            org_id: None,
            project_id: None,
        })
    }

    async fn team_alias(&self, team_id: &str) -> Result<Option<String>, IdentityLookupError> {
        self.recorder.push(&format!("team_alias:{team_id}"));
        Ok(Some("team-alias-1".to_owned()))
    }
}

struct FakeDeployments {
    model_info: JsonObject,
}

impl ServedDeployments for FakeDeployments {
    fn model_info(&self, _deployment_id: &str) -> Option<&JsonObject> {
        Some(&self.model_info)
    }
}

struct Harness {
    recorder: Recorder,
    updates: Arc<FakeUpdates>,
    alerts: Arc<FakeAlerts>,
    names: WrittenNames,
    tracker: Arc<CostTracker>,
    _tracebacks: watch::Sender<TracebackPolicy>,
    tasks: TaskTracker,
}

fn harness(charged: bool) -> Harness {
    harness_with(charged, settings(), None, None)
}

struct TrackerParts {
    recorder: Recorder,
    updates: Arc<FakeUpdates>,
    alerts: Arc<FakeAlerts>,
    reservations: Arc<FakeReservations>,
    counters: Arc<dyn CallbackCounters>,
    identity: Option<Arc<dyn FailureIdentityLookup>>,
}

fn tracker_parts(identity: Option<Arc<FakeIdentity>>) -> TrackerParts {
    let recorder = Recorder::default();
    let updates = Arc::new(FakeUpdates {
        recorder: recorder.clone(),
        inputs: Arc::default(),
    });
    let alerts = Arc::new(FakeAlerts {
        recorder: recorder.clone(),
        failed: Journal::default(),
    });
    let reservations = Arc::new(FakeReservations {
        recorder: recorder.clone(),
    });
    let counters: Arc<dyn CallbackCounters> = Arc::new(FakeCounters {
        recorder: recorder.clone(),
    });
    let identity_port = identity.map(|fake| -> Arc<dyn FailureIdentityLookup> { fake });
    TrackerParts {
        recorder,
        updates,
        alerts,
        reservations,
        counters,
        identity: identity_port,
    }
}

fn harness_with(
    charged: bool,
    settings: CallbackSettings,
    identity: Option<Arc<FakeIdentity>>,
    deployments: Option<Arc<dyn ServedDeployments>>,
) -> Harness {
    let parts = tracker_parts(identity);
    let updates_port: Arc<dyn SpendCacheUpdates> = Arc::<FakeUpdates>::clone(&parts.updates);
    let alerts_port: Arc<dyn CallbackAlerts> = Arc::<FakeAlerts>::clone(&parts.alerts);
    let (sender, tracebacks) = watch::channel(TracebackPolicy::default());
    let names: WrittenNames = Arc::default();
    let tracker = Arc::new(CostTracker {
        settings,
        reservations: Arc::<FakeReservations>::clone(&parts.reservations),
        batch: Arc::new(FakeBatch {
            recorder: parts.recorder.clone(),
        }),
        cache: Arc::new(FakeCache),
        counters: parts.counters,
        write: Arc::new(FakeWrite {
            charged,
            recorder: parts.recorder.clone(),
            names: Arc::clone(&names),
        }),
        updates: Some(updates_port),
        alerts: alerts_port,
        identity: parts.identity,
        deployments: Arc::new(move || deployments.clone()),
        clock: Arc::new(SystemClock),
        tracebacks,
        tasks: TaskTracker::new(),
    });
    let tasks = tracker.tasks.clone();
    Harness {
        recorder: parts.recorder,
        updates: parts.updates,
        alerts: parts.alerts,
        names,
        tracker,
        _tracebacks: sender,
        tasks,
    }
}

fn settings() -> CallbackSettings {
    CallbackSettings {
        spend_updates: SpendUpdates::Allowed,
        policy: Arc::new(SpendSanitizePolicy {
            store_bodies: false,
            max_string_length: 1024,
        }),
        polling: PollSettings {
            initial_interval: Duration::from_secs(5),
            max_interval: Duration::from_secs(60),
            timeout: Duration::from_secs(3600),
            enabled: true,
        },
        end_user: EndUserCostTrackingSettings::default(),
    }
}

fn internal_metadata() -> JsonObject {
    let mut internal = JsonObject::new();
    internal.insert(
        "user_api_key".to_owned(),
        Json::Text("hashed-key".to_owned()),
    );
    internal.insert(
        "user_api_key_user_id".to_owned(),
        Json::Text("u1".to_owned()),
    );
    internal.insert(
        "user_api_key_team_id".to_owned(),
        Json::Text("t1".to_owned()),
    );
    internal.insert(
        "user_api_key_end_user_id".to_owned(),
        Json::Text("eu1".to_owned()),
    );
    internal.insert(
        "user_api_key_budget_reservation".to_owned(),
        Json::Object(reservation_payload()),
    );
    internal
}

fn metadata() -> JsonObject {
    let mut params = JsonObject::new();
    params.insert(
        "litellm_metadata".to_owned(),
        Json::Object(internal_metadata()),
    );
    params.insert("metadata".to_owned(), Json::Object(JsonObject::new()));
    params
}

fn call_with_metadata(
    internal: JsonObject,
    cost_value: Json,
    call_type: &str,
    response: CallbackResponse,
) -> SuccessCall {
    let mut success = call(cost_value, call_type, response);
    let Some(Json::Object(params)) = success.kwargs.get_mut("litellm_params") else {
        panic!("litellm_params is an object");
    };
    params.insert("litellm_metadata".to_owned(), Json::Object(internal));
    success
}

fn set_debug_info(success: &mut SuccessCall, value: Json) {
    let Some(Json::Object(standard)) = success.kwargs.get_mut("standard_logging_object") else {
        panic!("standard_logging_object is an object");
    };
    standard.insert("response_cost_failure_debug_info".to_owned(), value);
}

fn failed_messages(harness: &Harness) -> Vec<String> {
    harness
        .alerts
        .failed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn reservation_payload() -> JsonObject {
    let mut entry = JsonObject::new();
    entry.insert("entity_type".to_owned(), Json::Text("key".to_owned()));
    entry.insert("entity_id".to_owned(), Json::Text("hashed-key".to_owned()));
    let mut payload = JsonObject::new();
    payload.insert(
        "reserved_cost".to_owned(),
        Json::Number(Number::from_f64(1.0).unwrap()),
    );
    payload.insert("entries".to_owned(), Json::List(vec![Json::Object(entry)]));
    payload.insert("finalized".to_owned(), Json::Bool(false));
    payload.insert("callback_bound".to_owned(), Json::Bool(false));
    payload
}

fn cost(value: f64) -> Json {
    Json::Number(Number::from_f64(value).unwrap())
}

fn tool_calling_response() -> CallbackResponse {
    let body: JsonObject = serde_json::from_str(
        r#"{"id":"resp-1","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{}"}}]}}]}"#,
    )
    .expect("the tool-calling body");
    CallbackResponse::Mapping(body)
}

fn realtime_call(name: &str) -> Json {
    let text = format!(
        r#"{{"id":"call-2","type":"function","function":{{"name":"{name}","arguments":"{{}}"}}}}"#
    );
    serde_json::from_str(&text).expect("the realtime tool call")
}

fn call(cost_value: Json, call_type: &str, response: CallbackResponse) -> SuccessCall {
    let mut kwargs = JsonObject::new();
    kwargs.insert("call_type".to_owned(), Json::Text(call_type.to_owned()));
    kwargs.insert("model".to_owned(), Json::Text("gpt-test".to_owned()));
    kwargs.insert("stream".to_owned(), Json::Bool(false));
    kwargs.insert("litellm_params".to_owned(), Json::Object(metadata()));
    let mut standard = JsonObject::new();
    standard.insert("response_cost".to_owned(), cost_value);
    standard.insert("model_id".to_owned(), Json::Text("deployment-1".to_owned()));
    kwargs.insert("standard_logging_object".to_owned(), Json::Object(standard));
    SuccessCall {
        kwargs,
        response,
        start_time: moment(),
        end_time: moment(),
    }
}

fn interaction(status: &str, id: Option<&str>) -> CallbackResponse {
    let id_json = id.map_or_else(|| "null".to_owned(), |value| format!("\"{value}\""));
    let text = format!("{{\"id\":{id_json},\"status\":\"{status}\"}}");
    let parsed: InteractionsApiResponse = serde_json::from_str(&text).unwrap();
    CallbackResponse::Interaction(Box::new(parsed))
}

fn moment() -> SpendTimestamp {
    SpendTimestamp::Naive(
        NaiveDateTime::parse_from_str("2026-01-02T03:04:05", "%Y-%m-%dT%H:%M:%S").unwrap(),
    )
}

#[tokio::test]
async fn settles_write_counters_cache_update_and_alert_in_order() {
    let harness = harness(true);
    track_success(
        &harness.tracker,
        call(cost(2.5), "acompletion", CallbackResponse::Absent),
    )
    .await;
    assert_eq!(
        harness.recorder.names(),
        vec![
            "reconcile",
            "batch",
            "write",
            "counters",
            "cache_update",
            "alert"
        ]
    );
    let checked = {
        let inputs = harness
            .updates
            .inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let input = inputs.first().expect("one cache update");
        assert_eq!(input.token.as_deref(), Some("hashed-key"));
        assert_eq!(input.user_id.as_deref(), Some("u1"));
        assert_eq!(input.team_id.as_deref(), Some("t1"));
        assert_eq!(input.end_user_id.as_deref(), Some("eu1"));
        assert_eq!(input.response_cost, Some(Decimal::new(25, 1)));
        inputs.len()
    };
    assert_eq!(checked, 1);
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn false_charged_stops_cache_update_and_alert_after_release() {
    let harness = harness(false);
    track_success(
        &harness.tracker,
        call(cost(2.5), "acompletion", CallbackResponse::Absent),
    )
    .await;
    assert_eq!(
        harness.recorder.names(),
        vec!["reconcile", "batch", "write", "release"]
    );
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn standard_object_null_cost_suppresses_the_kwargs_cost() {
    let harness = harness(true);
    let mut success = call(Json::Null, "acompletion", CallbackResponse::Absent);
    success.kwargs.insert("response_cost".to_owned(), cost(9.0));
    track_success(&harness.tracker, success).await;
    let names = harness.recorder.names();
    assert!(names.iter().any(|name| name == "release"));
    assert!(!names.iter().any(|name| name == "write"));
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn nonfinal_batch_retrieve_releases_without_a_write() {
    let harness = harness(true);
    let response = CallbackResponse::Batch(super::response::BatchFields {
        status: Some("in_progress".to_owned()),
        output_file_id: None,
        request_counts: None,
    });
    track_success(
        &harness.tracker,
        call(cost(2.5), "aretrieve_batch", response),
    )
    .await;
    assert_eq!(harness.recorder.names(), vec!["release"]);
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn final_batch_retrieve_charges() {
    let harness = harness(true);
    let response = CallbackResponse::Batch(super::response::BatchFields {
        status: Some("completed".to_owned()),
        output_file_id: Some("file-out".to_owned()),
        request_counts: None,
    });
    track_success(
        &harness.tracker,
        call(cost(2.5), "aretrieve_batch", response),
    )
    .await;
    assert!(harness.recorder.names().iter().any(|name| name == "write"));
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn missing_cost_without_a_standard_object_reports_a_tracking_failure() {
    let harness = harness(true);
    let mut success = call(Json::Null, "acompletion", CallbackResponse::Absent);
    success.kwargs.shift_remove("standard_logging_object");
    track_success(&harness.tracker, success).await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert_eq!(harness.recorder.names(), vec!["release", "failed_alert"]);
}

#[tokio::test]
async fn missing_cost_stream_without_a_complete_response_reports_nothing() {
    let harness = harness(true);
    let mut success = call(Json::Null, "acompletion", CallbackResponse::Absent);
    success.kwargs.insert("stream".to_owned(), Json::Bool(true));
    track_success(&harness.tracker, success).await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert_eq!(harness.recorder.names(), vec!["release"]);
}

#[tokio::test]
async fn websocket_missing_cost_skips_without_a_standard_object() {
    let harness = harness(true);
    let mut success = call(Json::Null, "_arealtime", CallbackResponse::Absent);
    success.kwargs.shift_remove("standard_logging_object");
    track_success(&harness.tracker, success).await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert_eq!(harness.recorder.names(), vec!["release"]);
}

#[tokio::test]
async fn missing_cost_with_no_model_skips_without_a_standard_object() {
    let harness = harness(true);
    let mut success = call(Json::Null, "acompletion", CallbackResponse::Absent);
    success.kwargs.shift_remove("standard_logging_object");
    success.kwargs.shift_remove("model");
    track_success(&harness.tracker, success).await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert_eq!(harness.recorder.names(), vec!["release"]);
}

#[tokio::test]
async fn missing_cost_with_an_empty_model_skips_without_a_standard_object() {
    let harness = harness(true);
    let mut success = call(Json::Null, "acompletion", CallbackResponse::Absent);
    success.kwargs.shift_remove("standard_logging_object");
    success
        .kwargs
        .insert("model".to_owned(), Json::Text(String::new()));
    track_success(&harness.tracker, success).await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert_eq!(harness.recorder.names(), vec!["release"]);
}

#[tokio::test]
async fn present_standard_object_without_cost_still_reports_for_a_nonstreaming_call() {
    let harness = harness(true);
    let mut success = call(Json::Null, "acompletion", CallbackResponse::Absent);
    success.kwargs.insert("response_cost".to_owned(), cost(3.0));
    success.kwargs.shift_remove("model");
    track_success(&harness.tracker, success).await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert_eq!(harness.recorder.names(), vec!["release", "failed_alert"]);
}

#[tokio::test]
async fn serialized_event_reaches_the_same_write_path() {
    let harness = harness(true);
    let success = call(cost(2.5), "acompletion", CallbackResponse::Absent);
    let line = serialize_event(&harness.tracker, &success).await.unwrap();
    run_spend_event(&harness.tracker, &line).await;
    assert!(harness.recorder.names().iter().any(|name| name == "write"));
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn an_offloaded_tool_calling_event_keeps_its_invoked_names() {
    let harness = harness(true);
    let mut success = call(cost(2.5), "acompletion", tool_calling_response());
    success.kwargs.insert(
        "realtime_tool_calls".to_owned(),
        Json::List(vec![realtime_call("speak")]),
    );
    let line = serialize_event(&harness.tracker, &success).await.unwrap();
    run_spend_event(&harness.tracker, &line).await;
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
async fn undecodable_event_is_discarded_without_a_write() {
    let harness = harness(true);
    run_spend_event(&harness.tracker, b"{\"version\":").await;
    assert!(harness.recorder.names().is_empty());
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn a_pollable_unbilled_interaction_keeps_the_reservation() {
    let harness = harness(true);
    track_success(
        &harness.tracker,
        call(
            Json::Null,
            "acreate_interaction",
            interaction("queued", Some("int-1")),
        ),
    )
    .await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert!(harness.recorder.names().is_empty());
}

#[tokio::test]
async fn an_unpollable_unbilled_interaction_releases_without_an_alert() {
    let harness = harness(true);
    track_success(
        &harness.tracker,
        call(
            Json::Null,
            "acreate_interaction",
            interaction("failed", Some("int-1")),
        ),
    )
    .await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert_eq!(harness.recorder.names(), vec!["release"]);
}

#[tokio::test]
async fn requires_action_without_usage_releases_and_reports_the_failure() {
    let harness = harness(true);
    track_success(
        &harness.tracker,
        call(
            Json::Null,
            "acreate_interaction",
            interaction("requires_action", Some("int-1")),
        ),
    )
    .await;
    harness.tasks.close();
    harness.tasks.wait().await;
    assert_eq!(harness.recorder.names(), vec!["release", "failed_alert"]);
}

#[test]
fn only_absent_and_mapping_responses_can_leave_the_process() {
    assert!(CallbackResponse::Absent.is_offloadable());
    assert!(CallbackResponse::Mapping(JsonObject::new()).is_offloadable());
    assert!(!CallbackResponse::Other.is_offloadable());
    assert!(!interaction("in_progress", Some("int-1")).is_offloadable());
    let batch = CallbackResponse::Batch(super::response::BatchFields {
        status: Some("in_progress".to_owned()),
        output_file_id: None,
        request_counts: None,
    });
    assert!(!batch.is_offloadable());
}

#[test]
fn every_reservation_entity_kind_parses_from_its_name() {
    let kinds = [
        ("key", CounterEntityType::Key),
        ("team", CounterEntityType::Team),
        ("team_member", CounterEntityType::TeamMember),
        ("user", CounterEntityType::User),
        ("end_user", CounterEntityType::EndUser),
        ("tag", CounterEntityType::Tag),
        ("model_access_group", CounterEntityType::ModelAccessGroup),
        ("organization", CounterEntityType::Organization),
        ("project", CounterEntityType::Project),
    ];
    let entries: Vec<Json> = kinds
        .iter()
        .map(|(name, _kind)| {
            let mut entry = JsonObject::new();
            entry.insert("entity_type".to_owned(), Json::Text((*name).to_owned()));
            entry.insert("entity_id".to_owned(), Json::Text("e1".to_owned()));
            Json::Object(entry)
        })
        .collect();
    let mut payload = JsonObject::new();
    payload.insert("reserved_cost".to_owned(), cost(0.5));
    payload.insert("entries".to_owned(), Json::List(entries));
    let mut metadata = JsonObject::new();
    metadata.insert(
        "user_api_key_budget_reservation".to_owned(),
        Json::Object(payload),
    );
    let handle = super::reservation::handle_from_metadata(&metadata).unwrap();
    let state = lock(&handle.0);
    let parsed: Vec<CounterEntityType> = state
        .entries
        .iter()
        .map(|entry| entry.entity_type.clone())
        .collect();
    let expected: Vec<CounterEntityType> = kinds.iter().map(|(_name, kind)| kind.clone()).collect();
    assert_eq!(parsed, expected);
    assert_eq!(state.reserved_cost, Decimal::new(5, 1));
}

#[test]
fn json_helpers_read_only_the_declared_shapes() {
    let number = Json::Number(Number::from(5_u64));
    assert_eq!(
        super::json::decimal_of(Some(&number)),
        Some(Decimal::new(5, 0))
    );
    assert_eq!(
        super::json::decimal_of(Some(&Json::Text("5".to_owned()))),
        None
    );
    assert_eq!(super::json::decimal_of(None), None);
    let tags = vec![Json::Text("a".to_owned()), Json::Text("b".to_owned())];
    assert_eq!(
        super::json::tag_slice(Some(&Json::List(tags.clone()))).map(<[Json]>::len),
        Some(2)
    );
    assert_eq!(
        super::json::tag_slice(Some(&Json::Text("a".to_owned()))),
        None
    );
    assert_eq!(super::json::tag_slice(None), None);
    assert_eq!(super::json::data_values(&tags).unwrap().len(), 2);
    assert_eq!(
        super::json::json_text(&Json::Text("a".to_owned())).unwrap(),
        "\"a\""
    );
}

fn collector_prompt_call() -> SuccessCall {
    let kwargs = serde_json::from_str(
        r#"{
        "litellm_params":{"preset_cache_key":"cached","proxy_server_request":{"body":"prompt"}},
        "standard_logging_object":{"messages":["prompt"],"response":"answer"}
    }"#,
    )
    .unwrap();
    SuccessCall {
        kwargs,
        response: CallbackResponse::Absent,
        start_time: moment(),
        end_time: moment(),
    }
}

#[rstest]
#[case::environment(PromptSource::Environment)]
#[case::database(PromptSource::Database)]
#[case::managed(PromptSource::Managed)]
#[case::missing_secret(PromptSource::MissingSecret)]
#[case::yaml(PromptSource::Yaml)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collector_follows_prompt_and_cache_settings_between_events(#[case] source: PromptSource) {
    let state = state_for(&empty_config());
    let shared = &state.shared;
    let mut options = settings();
    let tasks = TaskTracker::new();
    options.policy = event_policy(&state, &tasks);
    let harness = harness_with(true, options, None, None);
    source.change(shared, true).await;
    let success = collector_prompt_call();
    let first = serialize_event(&harness.tracker, &success).await.unwrap();
    let visible = decode_spend_event(&first).unwrap();
    assert_eq!(
        visible.litellm_params.preset_cache_key.as_deref(),
        Some("Cache OFF")
    );
    assert!(visible.litellm_params.proxy_server_request.is_some());
    let logged = visible.standard_logging_object.unwrap();
    assert!(logged.contains_key("messages"));
    assert!(logged.contains_key("response"));
    source.change(shared, false).await;
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    shared.cache_reinit.init_cache(&params).unwrap();
    let second = serialize_event(&harness.tracker, &success).await.unwrap();
    let hidden = decode_spend_event(&second).unwrap();
    assert_eq!(
        hidden.litellm_params.preset_cache_key.as_deref(),
        Some("cached")
    );
    assert!(hidden.litellm_params.proxy_server_request.is_none());
    let redacted = hidden.standard_logging_object.unwrap();
    assert!(!redacted.contains_key("messages"));
    assert!(!redacted.contains_key("response"));
    tasks.close();
    tasks.wait().await;
    harness.tasks.close();
    harness.tasks.wait().await;
}
