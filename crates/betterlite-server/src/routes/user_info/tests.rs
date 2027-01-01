#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationSystemClock;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::types::Config;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_server_management::management_effects::fixtures::harness::parent_span;
use betterlite_server_management::management_effects::fixtures::journal::Journal as FixtureJournal;
use betterlite_server_management::management_effects::fixtures::transports::{
    FakeTransportError, RecordingSpanTransport, SpanHook,
};
use betterlite_server_management::user_info::source::{
    AdminRows, UserInfoStore, UserInfoStoreError,
};
use chrono::{DateTime, Utc};
use opentelemetry::trace::SpanContext;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::usage::{BudgetCounters, CountersSource};
use super::{ErasedManagementSpan, RouteState, SpanTransport, V1_PATH, V2_PATH, user_info};
use crate::app::callbacks::telemetry;
use crate::auth_context::testing::master_caller;
use crate::budget_services::tests::support::{cache, disabled_services, seed_spend};
use crate::management_payload::otel_span::ManagementSpanTransport;
use crate::mcp_toolsets_and_sessions::RequestParentSpan;
use crate::routes::tests::{empty_config, state_for};
use crate::shadow_evaluation::pipeline::{JobSpendFuture, JobSpendReader};

const USER_FIXTURE: &str = r#"{
    "user_id": "u1",
    "user_email": "u1@example.com",
    "model_max_budget": {"gpt-4": {"max_budget": 100, "budget_duration": "1h"}}
}"#;

struct Store {
    row: LiteLLMUserTable,
}

#[async_trait]
impl UserInfoStore for Store {
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        Ok((self.row.user_id == user_id).then(|| self.row.clone()))
    }

    async fn user_with_object_permission(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        Ok((self.row.user_id == user_id).then(|| self.row.clone()))
    }

    async fn keys(
        &self,
        _user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UserInfoStoreError> {
        Ok(Vec::new())
    }

    async fn teams(
        &self,
        _team_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamTable>, UserInfoStoreError> {
        Ok(Vec::new())
    }

    async fn admin_rows(&self) -> Result<AdminRows, UserInfoStoreError> {
        Ok(AdminRows::default())
    }
}

struct SpendReader {
    spend: Decimal,
    keys: Mutex<Vec<String>>,
}

impl SpendReader {
    fn recorded(&self) -> Vec<String> {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl JobSpendReader for SpendReader {
    fn read_spend<'reader>(
        &'reader self,
        counter_key: &'reader str,
        _fallback_spend: Decimal,
        _max_budget: Decimal,
    ) -> JobSpendFuture<'reader> {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(counter_key.to_owned());
        let spend = self.spend;
        Box::pin(async move { Ok(spend) })
    }
}

struct FixedCounters {
    reader: Arc<dyn JobSpendReader>,
}

impl CountersSource for FixedCounters {
    fn counters(&self) -> Option<Arc<dyn JobSpendReader>> {
        Some(Arc::clone(&self.reader))
    }
}

struct Hours;

impl DurationParser for Hours {
    fn seconds(&self, spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        (spec == "1h").then_some(3600)
    }
}

#[derive(Deserialize)]
struct V2Body {
    model_max_budget_usage: BTreeMap<String, ModelUsage>,
}

#[derive(Deserialize)]
struct ModelUsage {
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    current_spend: Decimal,
}

// the shared fixture records each hook; the route's span port cannot fail, so its error is dropped
struct RecordingTelemetry(Arc<RecordingSpanTransport>);

async fn recorded<Hook>(hook: Hook) -> Result<(), Infallible>
where
    Hook: Future<Output = Result<(), FakeTransportError>>,
{
    let _outcome = hook.await;
    Ok(())
}

#[async_trait]
impl ManagementSpanTransport for RecordingTelemetry {
    type Error = Infallible;

    async fn success_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        recorded(self.0.success_hook(payload, parent_otel_span)).await
    }

    async fn failure_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        recorded(self.0.failure_hook(payload, parent_otel_span)).await
    }
}

fn recording_transport() -> (Arc<RecordingSpanTransport>, Arc<SpanTransport>) {
    let recorder = Arc::new(RecordingSpanTransport {
        events: FixtureJournal::default(),
        sent: FixtureJournal::default(),
        fails: false,
    });
    let erased: Arc<ErasedManagementSpan> = Arc::new(RecordingTelemetry(Arc::clone(&recorder)));
    (recorder, Arc::new(SpanTransport(erased)))
}

fn route_state(reader: Arc<dyn JobSpendReader>) -> RouteState {
    let counters: Arc<dyn CountersSource> = Arc::new(FixedCounters { reader });
    route_state_with(counters)
}

fn route_state_with(counters: Arc<dyn CountersSource>) -> RouteState {
    let config = empty_config();
    let server = state_for(&config);
    let store: Arc<dyn UserInfoStore> = Arc::new(Store {
        row: serde_json::from_str(USER_FIXTURE).expect("the user fixture decodes"),
    });
    let durations: Arc<dyn DurationParser + Send + Sync> = Arc::new(Hours);
    RouteState {
        server,
        database: None,
        store: Some(store),
        lookup: None,
        counters,
        management: None,
        clock: Arc::new(InvalidationSystemClock),
        durations,
    }
}

fn application(state: RouteState) -> Router {
    Router::new()
        .route(V1_PATH, get(user_info))
        .route(V2_PATH, get(user_info))
        .with_state(state)
        .layer(Extension(master_caller()))
        .layer(Extension(TaskTracker::new()))
}

// The V2 projection reads the limiter's own counter through the shared spend services, not a database row.
#[tokio::test]
async fn v2_projection_reads_the_limiter_spend_counter() {
    let reader = Arc::new(SpendReader {
        spend: Decimal::TWO,
        keys: Mutex::new(Vec::new()),
    });
    let concrete = Arc::clone(&reader);
    let spend_reader: Arc<dyn JobSpendReader> = concrete;
    let response = application(route_state(spend_reader))
        .oneshot(
            Request::get("/v2/user/info?user_id=u1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let parsed: V2Body = serde_json::from_slice(&body).expect("the v2 body decodes");
    let usage = parsed
        .model_max_budget_usage
        .get("gpt-4")
        .expect("the gpt-4 usage entry");
    assert_eq!(usage.current_spend, Decimal::TWO);
    assert_eq!(
        reader.recorded(),
        vec![String::from("user_model_spend:u1:gpt-4:1h")]
    );
}

// A route without the auth extension answers the auth layer's 401 before the projection runs.
#[tokio::test]
async fn missing_credentials_answer_unauthorized() {
    let reader = Arc::new(SpendReader {
        spend: Decimal::ZERO,
        keys: Mutex::new(Vec::new()),
    });
    let spend_reader: Arc<dyn JobSpendReader> = reader;
    let gateway = Router::new()
        .route(V1_PATH, get(user_info))
        .route(V2_PATH, get(user_info))
        .with_state(route_state(spend_reader))
        .layer(Extension(TaskTracker::new()));
    let response = gateway
        .oneshot(Request::get("/user/info").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// An installed BudgetServices without settlement still answers V2 usage from the limiter's live counter.
#[tokio::test]
async fn installed_services_without_settlement_report_the_limiter_spend() {
    let limiter_cache = cache();
    seed_spend(&limiter_cache, "user_model_spend:u1:gpt-4:1h", 5.0_f64);
    let counters: Arc<dyn CountersSource> = Arc::new(BudgetCounters {
        budget: Arc::new(Mutex::new(Some(Arc::new(disabled_services(
            &limiter_cache,
        ))))),
    });
    let response = application(route_state_with(counters))
        .oneshot(
            Request::get("/v2/user/info?user_id=u1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let parsed: V2Body = serde_json::from_slice(&body).expect("the v2 body decodes");
    let usage = parsed
        .model_max_budget_usage
        .get("gpt-4")
        .expect("the gpt-4 usage entry");
    assert_eq!(usage.current_spend, Decimal::from(5_i32));
}

// The success hook runs once per call and stamps the caller's parent span.
#[tokio::test]
async fn management_success_emits_a_span_with_the_callers_parent() {
    let parent = parent_span();
    let trace_id = parent.context.trace_id();
    let (recorder, transport) = recording_transport();
    let reader: Arc<dyn JobSpendReader> = Arc::new(SpendReader {
        spend: Decimal::ZERO,
        keys: Mutex::new(Vec::new()),
    });
    let mut state = route_state(reader);
    state.management = Some(transport);
    let mut request = Request::get("/v2/user/info?user_id=u1")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(RequestParentSpan(parent));
    let response = application(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let spans = recorder.sent.entries();
    assert_eq!(spans.len(), 1, "the success hook runs once");
    let span = spans.first().expect("the recorded span");
    assert_eq!(span.hook, SpanHook::Success);
    assert_eq!(span.route, "user_info_v2");
    assert_eq!(
        span.parent.as_ref().map(SpanContext::trace_id),
        Some(trace_id)
    );
    assert!(span.exception.is_none());
}

// A failed call reports its exception through the failure hook and the same parent span.
#[tokio::test]
async fn management_failure_emits_a_span_with_the_callers_parent() {
    let parent = parent_span();
    let trace_id = parent.context.trace_id();
    let (recorder, transport) = recording_transport();
    let reader: Arc<dyn JobSpendReader> = Arc::new(SpendReader {
        spend: Decimal::ZERO,
        keys: Mutex::new(Vec::new()),
    });
    let mut state = route_state(reader);
    state.management = Some(transport);
    let mut request = Request::get("/user/info?user_id=absent")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(RequestParentSpan(parent));
    let response = application(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let spans = recorder.sent.entries();
    assert_eq!(spans.len(), 1, "the failure hook runs once");
    let span = spans.first().expect("the recorded span");
    assert_eq!(span.hook, SpanHook::Failure);
    assert_eq!(span.route, "user_info");
    assert_eq!(
        span.parent.as_ref().map(SpanContext::trace_id),
        Some(trace_id)
    );
    assert!(span.exception.is_some());
}

const OTEL_CALLBACK: &str = "litellm_settings:\n  callbacks: [\"otel\"]\n";

fn callback_config(source: &str) -> Config {
    let lookup = BTreeMap::<String, String>::new();
    let loader = ConfigLoader { lookup };
    loader.load(source).expect("the callback config loads")
}

fn policy() -> Arc<ProxyPolicy> {
    let primary = BTreeMap::new();
    let fallback = BTreeMap::new();
    Arc::new(ProxyPolicy {
        no_proxy: String::new(),
        primary,
        fallback,
        warnings: Vec::new(),
    })
}

// The B3842 switch reads the environment once, and an unreadable value counts as off.
#[test]
fn v2_flag_reads_the_environment() {
    let enabled = BTreeMap::from([(String::from("LITELLM_OTEL_V2"), String::from("true"))]);
    assert!(telemetry::otel_v2_enabled(&enabled));
    let absent = BTreeMap::<String, String>::new();
    assert!(!telemetry::otel_v2_enabled(&absent));
    let broken = BTreeMap::from([(String::from("LITELLM_OTEL_V2"), String::from("maybe"))]);
    assert!(!telemetry::otel_v2_enabled(&broken));
}

// A listed otel callback with V2 off builds the span transport the routes then hand to the wrapper.
#[test]
fn otel_listed_builds_transport() {
    let environment = BTreeMap::<String, String>::new();
    let proxy = policy();
    let transport = telemetry::management_transport(
        &callback_config(OTEL_CALLBACK),
        &environment,
        &proxy,
        false,
        Arc::new(PrivacySettings::default()),
    )
    .expect("the management transport builds");
    assert!(transport.is_some());
}

// Without an otel callback the legacy logger LiteLLM imports is absent, so no transport exists.
#[test]
fn absent_without_otel_callback() {
    let environment = BTreeMap::<String, String>::new();
    let proxy = policy();
    let transport = telemetry::management_transport(
        &callback_config(""),
        &environment,
        &proxy,
        false,
        Arc::new(PrivacySettings::default()),
    )
    .expect("the management transport resolves");
    assert!(transport.is_none());
}

// Under LITELLM_OTEL_V2 the v2 span path owns management spans, so the legacy transport stays absent.
#[test]
fn absent_under_otel_v2() {
    let environment = BTreeMap::<String, String>::new();
    let proxy = policy();
    let transport = telemetry::management_transport(
        &callback_config(OTEL_CALLBACK),
        &environment,
        &proxy,
        true,
        Arc::new(PrivacySettings::default()),
    )
    .expect("the management transport resolves");
    assert!(transport.is_none());
}
