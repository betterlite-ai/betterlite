use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_enqueued_refund::BatchEnqueuedRefundError;
use betterlite_core::api::batch_enqueued_refund::record::ReservationRecord;
use betterlite_core::api::batch_enqueued_reserve::{
    BatchEnqueuedTokenReservation, BatchEnqueuedTokenScope, ReservationBackend, ScopeKey,
};
use betterlite_core::routes::CallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::StandardCallbackDynamicParams;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::limiter_records::{RateLimitResponse, RateLimitStatus, RateLimitType};
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use indexmap::IndexMap;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pre_call_hook::walk::ports::EndpointPreCallHook as _;
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::testing_fakes::FakeCache;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;

const PAYLOAD: &str = r#"{
    "id": "payload",
    "trace_id": "trace-1",
    "session_id": "session-1",
    "litellm_call_id": null,
    "call_type": "acompletion",
    "stream": false,
    "response_cost": 2.5,
    "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "custom_llm_provider": "openai",
    "total_tokens": 0,
    "prompt_tokens": 0,
    "completion_tokens": 0,
    "startTime": 1767313445,
    "endTime": 1767313446,
    "completionStartTime": 0,
    "response_time": 0,
    "model_map_information": {},
    "model": "gpt-test",
    "api_base": "https://api.example",
    "metadata": {"user_api_key_hash": "key-1"},
    "saved_cache_cost": 0,
    "request_tags": [],
    "model_parameters": {},
    "hidden_params": {}
}"#;

pub(super) struct LimiterFixture {
    pub(super) cache: Arc<FakeCache>,
    pub(super) set: LimiterHookSet<RateLimitPreCallHook>,
}

pub(super) fn limiter_fixture() -> LimiterFixture {
    let fake = fake_limiter();
    let cache = Arc::clone(&fake.cache);
    let set = assemble_set(Arc::clone(&fake.batch_store), fake.hook);
    LimiterFixture { cache, set }
}

pub(super) fn limiter_fixture_with_batch(
    store: Arc<dyn BatchEnqueuedTokenStore>,
) -> LimiterFixture {
    let fake = fake_limiter();
    let cache = Arc::clone(&fake.cache);
    let set = assemble_set(store, fake.hook);
    LimiterFixture { cache, set }
}

fn assemble_set(
    store: Arc<dyn BatchEnqueuedTokenStore>,
    hook: Arc<RateLimitPreCallHook>,
) -> LimiterHookSet<RateLimitPreCallHook> {
    let factory = V3LimiterCallbacks::new(store, 60_i64);
    let stashes = Arc::new(RequestStashes::default());
    LimiterHookSet::assemble(&factory, hook, stashes)
}

pub(super) fn limited_auth() -> UserAPIKeyAuth {
    key_auth("key-1")
}

pub(super) fn key_auth(api_key: &str) -> UserAPIKeyAuth {
    let wire = format!(
        r#"{{"api_key": "{api_key}", "tpm_limit": 100, "rpm_limit": 10, "max_parallel_requests": 2}}"#
    );
    auth(&wire)
}

pub(super) fn auth(wire: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(wire).expect("the auth fixture parses");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the auth fixture builds")
}

pub(super) fn data(wire: &str) -> JsonMap {
    serde_json::from_str(wire).expect("the request fixture parses")
}

pub(super) fn json_value(wire: &str) -> JsonValue {
    serde_json::from_str(wire).expect("the response fixture parses")
}

pub(super) fn decision_json(wire: &str) -> Json {
    serde_json::from_str(wire).expect("the decision fixture parses")
}

pub(super) async fn admit(
    fixture: &LimiterFixture,
    auth: &UserAPIKeyAuth,
    data: &mut JsonMap,
) -> Result<(), ProxyHookError> {
    admit_call_type(fixture, auth, data, CallType::Acompletion).await
}

pub(super) async fn admit_call_type(
    fixture: &LimiterFixture,
    auth: &UserAPIKeyAuth,
    data: &mut JsonMap,
    call_type: CallType,
) -> Result<(), ProxyHookError> {
    admit_full(fixture, auth, data, call_type, EndpointType::Generic).await
}

pub(super) async fn admit_with_endpoint(
    fixture: &LimiterFixture,
    auth: &UserAPIKeyAuth,
    data: &mut JsonMap,
    endpoint: EndpointType,
) -> Result<(), ProxyHookError> {
    admit_full(fixture, auth, data, CallType::Acompletion, endpoint).await
}

async fn admit_full(
    fixture: &LimiterFixture,
    auth: &UserAPIKeyAuth,
    data: &mut JsonMap,
    call_type: CallType,
    endpoint: EndpointType,
) -> Result<(), ProxyHookError> {
    fixture
        .set
        .callbacks
        .endpoint_hook
        .pre_call_with_endpoint(auth, data, call_type, endpoint)
        .await
        .map(|_| ())
}

pub(super) fn proxy_exception(error: ProxyHookError) -> ProxyException {
    let ProxyHookError::Proxy(exception) = error else {
        panic!("the hook error is a proxy exception");
    };
    *exception
}

pub(super) fn payload(call_id: Option<&str>) -> StandardLoggingPayload {
    let mut parsed: StandardLoggingPayload =
        serde_json::from_str(PAYLOAD).expect("the logging payload parses");
    parsed.litellm_call_id = call_id.map(str::to_owned);
    parsed
}

pub(super) fn with_usage(
    mut payload: StandardLoggingPayload,
    response: Option<&str>,
    usage: Option<&str>,
) -> StandardLoggingPayload {
    payload.response = response.map(parse_json);
    payload.metadata.usage_object = usage.map(parse_json);
    payload
}

fn parse_json(wire: &str) -> Json {
    serde_json::from_str(wire).expect("the usage fixture parses")
}

pub(super) fn event(
    payload: StandardLoggingPayload,
    metadata: IndexMap<String, Json>,
) -> LoggerEvent {
    let dynamic: StandardCallbackDynamicParams = Json::Object(IndexMap::new());
    LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(dynamic),
        litellm_metadata: Arc::new(metadata),
        stream: false,
        guardrail_snapshot: None,
    }
}

pub(super) fn set_rate_limit_response(slot: &RequestStashSlot, limit: i64, remaining: i64) {
    let stash = slot.get().expect("the admitted request has a stash");
    let mut state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
    state.rate_limit_response = Some(RateLimitResponse {
        overall_code: String::from("OK"),
        statuses: vec![RateLimitStatus {
            code: String::from("OK"),
            current_limit: limit,
            limit_remaining: remaining,
            rate_limit_type: RateLimitType::Tokens,
            descriptor_key: String::from("api_key"),
            descriptor_value: Some(String::from("key-1")),
        }],
        reservation_windows: None,
    });
}

pub(super) fn batch_reservation(tokens: i64) -> BatchEnqueuedTokenReservation {
    BatchEnqueuedTokenReservation {
        tokens,
        scopes: vec![BatchEnqueuedTokenScope {
            key: ScopeKey::ApiKey,
            value: String::from("key-1"),
            limit: 1000_i64,
        }],
        backend: ReservationBackend::Memory,
        owner: String::from("key-1"),
        reserved_at_monotonic: 1.0_f64,
    }
}

#[derive(Default)]
pub(super) struct RecordingBatchStore {
    saved: Mutex<Vec<String>>,
    reservations: Mutex<BTreeMap<String, ReservationRecord>>,
    refunded: Mutex<Vec<ReservationRecord>>,
}

impl RecordingBatchStore {
    pub(super) fn saved(&self) -> Vec<String> {
        self.saved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn refunded(&self) -> Vec<ReservationRecord> {
        self.refunded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl BatchEnqueuedTokenStore for RecordingBatchStore {
    async fn save_reservation(
        &self,
        batch_id: &str,
        reservation: &BatchEnqueuedTokenReservation,
    ) -> Result<(), BatchEnqueuedRefundError> {
        self.saved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(String::from(batch_id));
        let record = ReservationRecord::from(reservation);
        let _replaced = self
            .reservations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(String::from(batch_id), record);
        Ok(())
    }

    async fn pop_reservation(
        &self,
        batch_id: &str,
    ) -> Result<Option<ReservationRecord>, BatchEnqueuedRefundError> {
        Ok(self
            .reservations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(batch_id))
    }

    async fn refund(
        &self,
        reservation: &ReservationRecord,
    ) -> Result<(), BatchEnqueuedRefundError> {
        self.refunded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(reservation.clone());
        Ok(())
    }
}
