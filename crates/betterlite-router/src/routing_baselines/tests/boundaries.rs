mod cases;

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;
use std::time::Duration;

use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_prediction_targets::plan_counting::ThinkingCacheSupport;
use betterlite_anthropic::cache_prediction_targets::target::{NativePredictionTarget, WireRequest};
use betterlite_core::routes::CallType;
use betterlite_models::baseline_history::model::{BaselineObservation, Outcome};
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup, ModelRegistry};
use betterlite_models::resolution::ResolutionContext;
use rstest::rstest;
use secrecy::SecretString;
use tokio::task::JoinSet;
use url::Url;

use self::cases::*;
use super::support::{
    BODY, BlockingCounter, CACHED_USAGE, CostMapInfo, DelayedCounter, MESSAGES_URL, Minimum,
    PLAIN_BODY, Prices, Router, ScriptedCounter, THINKING_BODY, TWO_PREFIXES, TestClock,
    TestCollector, Thinking, World, collector, database, event, finish_plain, headers, json,
    moment, object, registry, request, resolve, route, router_with_baseline, spec, usage,
};
use crate::routing_baselines::baseline::{Baseline, hardest_tier_models, models_in};
use crate::routing_baselines::collector::{
    BaselineLog, BaselineRouter, Clock, Collector, CompletionEvent, PreCallRequest, TokenCounter,
};
use crate::routing_baselines::pricing::{deployment_model_info, reference_cost};
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};
use indexmap::IndexMap;

struct EmptyLookup;

impl ModelInfoLookup for EmptyLookup {
    fn get_model_info(
        &self,
        model: &str,
        _model_cost: &JsonObject,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Option<JsonObject>> + Send {
        ready(
            model
                .is_empty()
                .then_some(object(r#"{"source":"empty-base"}"#)),
        )
    }

    fn clear_caches(&self) {}
}

#[derive(Clone, Copy)]
enum Boundary {
    SessionAtLimit,
    SessionTooLong,
    EmptyCallerHash,
    AvailableAtStart,
    AvailableBeforeStart,
    AvailableAfterNow,
    StatusNotOk,
    StreamComplete,
    TtlBoundary,
    RetentionBound,
    NegativeCount,
    ZeroCount,
    CountTimeout,
    RisingPrefixes,
    ThinkingUnsupported,
    ZeroCostUnpriced,
    OmittedTokenPrice,
    TieKeepsLargerName,
    TieKeepsLargerDeployment,
    TieMissingDeployment,
    HardestTierSkipsEmpty,
    RecipientUrl,
    RecipientKey,
    BodyNotObject,
    TwoBreakpoints,
    ApiKeyScope,
    ExpiredCountsArePruned,
    ImplicitCacheDetails,
    InvalidatedAttemptStaysUncertain,
    EmptyBaseModelFallsBack,
    BaseModelPricing,
    ReferenceRequestCacheCreation,
    ImplicitCacheCreationDetails,
    SessionUnicodeAtLimit,
    SessionUnicodeTooLong,
    CountBelowTimeout,
    CountUsesDeploymentApiBase,
    CountSlots,
}

#[rstest]
#[case::session_at_limit(Boundary::SessionAtLimit)]
#[case::session_too_long(Boundary::SessionTooLong)]
#[case::empty_caller_hash(Boundary::EmptyCallerHash)]
#[case::available_at_start(Boundary::AvailableAtStart)]
#[case::available_before_start(Boundary::AvailableBeforeStart)]
#[case::available_after_now(Boundary::AvailableAfterNow)]
#[case::status_not_ok(Boundary::StatusNotOk)]
#[case::stream_complete(Boundary::StreamComplete)]
#[case::ttl_boundary(Boundary::TtlBoundary)]
#[case::retention_bound(Boundary::RetentionBound)]
#[case::negative_count(Boundary::NegativeCount)]
#[case::zero_count(Boundary::ZeroCount)]
#[case::count_timeout(Boundary::CountTimeout)]
#[case::rising_prefixes(Boundary::RisingPrefixes)]
#[case::thinking_unsupported(Boundary::ThinkingUnsupported)]
#[case::zero_cost_unpriced(Boundary::ZeroCostUnpriced)]
#[case::omitted_token_price(Boundary::OmittedTokenPrice)]
#[case::tie_keeps_larger_name(Boundary::TieKeepsLargerName)]
#[case::tie_keeps_larger_deployment(Boundary::TieKeepsLargerDeployment)]
#[case::tie_missing_deployment(Boundary::TieMissingDeployment)]
#[case::hardest_tier_skips_empty(Boundary::HardestTierSkipsEmpty)]
#[case::recipient_url(Boundary::RecipientUrl)]
#[case::recipient_key(Boundary::RecipientKey)]
#[case::body_not_object(Boundary::BodyNotObject)]
#[case::two_breakpoints(Boundary::TwoBreakpoints)]
#[case::api_key_scope(Boundary::ApiKeyScope)]
#[case::expired_counts_are_pruned(Boundary::ExpiredCountsArePruned)]
#[case::implicit_cache_details(Boundary::ImplicitCacheDetails)]
#[case::invalidated_attempt_stays_uncertain(Boundary::InvalidatedAttemptStaysUncertain)]
#[case::empty_base_model_falls_back(Boundary::EmptyBaseModelFallsBack)]
#[case::base_model_pricing(Boundary::BaseModelPricing)]
#[case::reference_request_cache_creation(Boundary::ReferenceRequestCacheCreation)]
#[case::implicit_cache_creation_details(Boundary::ImplicitCacheCreationDetails)]
#[case::session_unicode_at_limit(Boundary::SessionUnicodeAtLimit)]
#[case::session_unicode_too_long(Boundary::SessionUnicodeTooLong)]
#[case::count_below_timeout(Boundary::CountBelowTimeout)]
#[case::count_uses_deployment_api_base(Boundary::CountUsesDeploymentApiBase)]
#[case::count_slots(Boundary::CountSlots)]
#[tokio::test]
async fn routing_baselines_boundaries(#[case] boundary: Boundary) {
    match boundary {
        Boundary::SessionAtLimit => session_at_limit().await,
        Boundary::SessionTooLong => session_too_long().await,
        Boundary::EmptyCallerHash => empty_caller_hash().await,
        Boundary::AvailableAtStart => available_at_start().await,
        Boundary::AvailableBeforeStart => available_before_start().await,
        Boundary::AvailableAfterNow => available_after_now().await,
        Boundary::StatusNotOk => status_not_ok().await,
        Boundary::StreamComplete => stream_complete().await,
        Boundary::TtlBoundary => ttl_boundary().await,
        Boundary::RetentionBound => retention_bound().await,
        Boundary::NegativeCount => negative_count().await,
        Boundary::ZeroCount => zero_count().await,
        Boundary::CountTimeout => count_timeout().await,
        Boundary::RisingPrefixes => rising_prefixes().await,
        Boundary::ThinkingUnsupported => thinking_unsupported().await,
        Boundary::ZeroCostUnpriced => zero_cost_unpriced().await,
        Boundary::OmittedTokenPrice => omitted_token_price().await,
        Boundary::TieKeepsLargerName => tie_larger_name().await,
        Boundary::TieKeepsLargerDeployment => tie_larger_deployment().await,
        Boundary::TieMissingDeployment => tie_missing_deployment().await,
        Boundary::HardestTierSkipsEmpty => hardest_tier_skips_empty(),
        Boundary::RecipientUrl => recipient_url().await,
        Boundary::RecipientKey => recipient_key().await,
        Boundary::BodyNotObject => body_not_object().await,
        Boundary::TwoBreakpoints => two_breakpoints().await,
        Boundary::ApiKeyScope => api_key_scope().await,
        Boundary::ExpiredCountsArePruned => expired_counts_are_pruned().await,
        Boundary::ImplicitCacheDetails => implicit_cache_details().await,
        Boundary::InvalidatedAttemptStaysUncertain => invalidated_stays_uncertain().await,
        Boundary::EmptyBaseModelFallsBack => empty_base_model_falls_back(),
        Boundary::BaseModelPricing => base_model_pricing().await,
        Boundary::ReferenceRequestCacheCreation => reference_cache_creation(),
        Boundary::ImplicitCacheCreationDetails => implicit_cache_creation().await,
        Boundary::SessionUnicodeAtLimit => session_unicode_at_limit().await,
        Boundary::SessionUnicodeTooLong => session_unicode_too_long().await,
        Boundary::CountBelowTimeout => count_below_timeout().await,
        Boundary::CountUsesDeploymentApiBase => count_uses_api_base().await,
        Boundary::CountSlots => count_slots().await,
    }
}

fn spawn_counts(
    collector: &Arc<Collector<TestClock, Router, BlockingCounter, Thinking, Minimum>>,
    target: &NativePredictionTarget,
) -> JoinSet<Option<i64>> {
    let mut tasks = JoinSet::new();
    for index in 0..9_u32 {
        let task_collector = Arc::clone(collector);
        let task_target = target.clone();
        let _task = tasks.spawn(async move {
            let body = json(&format!(r#"{{"a": {index}}}"#));
            task_collector.count(&task_target, &body).await
        });
    }
    tasks
}

async fn implicit_reason(details: &str) -> Option<String> {
    let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
    let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
    let headers = headers();
    let usage = usage(&format!(
        r#"{{"prompt_tokens": 20000, "completion_tokens": 10, "total_tokens": 20010, "prompt_tokens_details": {details}}}"#
    ));
    let event = event(
        WireRequest {
            headers: &headers,
            url: &url,
        },
        &usage,
        PLAIN_BODY,
    );
    collector.finalize(&mut log, &event).await;
    let observed = log.observation.expect("the request publishes");
    assert!(observed.observation.plan.is_none());
    observed.observation.reason
}

fn target() -> NativePredictionTarget {
    NativePredictionTarget {
        model: "claude-opus-5".to_owned(),
        api_key: SecretString::from("test-selected"),
        api_base: "https://api.anthropic.com".to_owned(),
    }
}

// The retention bound is read after 4097 distinct bodies have each been counted once.
async fn fill_counts(collector: &TestCollector, target: &NativePredictionTarget) {
    for index in 0..4097_u32 {
        let body = json(&format!(r#"{{"a": {index}}}"#));
        assert_eq!(collector.count(target, &body).await, Some(1));
    }
}

async fn with_session(session: &str) -> BaselineLog {
    let collector = collector(
        TestClock::at(100.0),
        router_with_baseline(),
        ScriptedCounter::fixed(5000),
    );
    let mut log = BaselineLog::default();
    let world = World::new();
    let route = route();
    let request = PreCallRequest {
        route: Some(&route),
        call_type: CallType::AnthropicMessages,
        caller_hash: "caller-hash",
        metadata_session: None,
        session_id: Some(session),
        call_session_id: None,
        internal_call: false,
        request_id: "req-1",
        started_at: 90.0,
    };
    collector
        .pre_call(&mut log, &request, &world.resolution())
        .await;
    log
}

async fn attached(counter: ScriptedCounter) -> (TestCollector, BaselineLog) {
    let collector = collector(TestClock::at(100.0), router_with_baseline(), counter);
    let mut log = BaselineLog::default();
    let world = World::new();
    let route = route();
    collector
        .pre_call(&mut log, &request(&route), &world.resolution())
        .await;
    (collector, log)
}

#[derive(Clone, Copy)]
enum FinishReply {
    Ok,
    Streamed,
    Failed,
}

async fn finish<C, R, T, S, M>(
    collector: &Collector<C, R, T, S, M>,
    log: &mut BaselineLog,
    reply: FinishReply,
    body: &str,
    router_model_id: &str,
) where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
    let headers = headers();
    let usage = usage(CACHED_USAGE);
    let mut event: CompletionEvent<'_> = event(
        WireRequest {
            headers: &headers,
            url: &url,
        },
        &usage,
        body,
    );
    match reply {
        FinishReply::Ok => event.status_code = 200,
        FinishReply::Streamed => {
            event.status_code = 200;
            event.stream = true;
            event.prompt_cache_response_complete = true;
        }
        FinishReply::Failed => event.status_code = 500,
    }
    event.router_model_id = Some(router_model_id);
    collector.finalize(log, &event).await;
}

async fn finalized(completion_start_time: f64) -> BaselineLog {
    let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
    let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
    let headers = headers();
    let usage = usage(CACHED_USAGE);
    let mut event = event(
        WireRequest {
            headers: &headers,
            url: &url,
        },
        &usage,
        BODY,
    );
    event.completion_start_time = completion_start_time;
    collector.finalize(&mut log, &event).await;
    log
}

async fn finished_with(reply: FinishReply) -> BaselineObservation {
    let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
    finish(&collector, &mut log, reply, BODY, "baseline").await;
    log.observation.expect("the attempt publishes").observation
}

async fn session_at_limit() {
    assert!(with_session(&"s".repeat(256)).await.context.is_some());
}

async fn session_too_long() {
    assert!(with_session(&"s".repeat(257)).await.context.is_none());
}

async fn empty_caller_hash() {
    let collector = collector(
        TestClock::at(100.0),
        router_with_baseline(),
        ScriptedCounter::fixed(5000),
    );
    let mut log = BaselineLog::default();
    let world = World::new();
    let route = route();
    let mut request = request(&route);
    request.caller_hash = "";
    collector
        .pre_call(&mut log, &request, &world.resolution())
        .await;
    assert!(log.context.is_none());
}

async fn available_at_start() {
    assert_eq!(
        finalized(90.0)
            .await
            .observation
            .map(|observed| observed.observation.outcome),
        Some(Outcome::Complete)
    );
}

async fn available_before_start() {
    let observed = finalized(89.9)
        .await
        .observation
        .expect("the attempt publishes");
    assert_eq!(observed.observation.outcome, Outcome::Uncertain);
    assert_eq!(observed.observation.available_at, 100.0);
}

async fn available_after_now() {
    let observed = finalized(100.1)
        .await
        .observation
        .expect("the attempt publishes");
    assert_eq!(observed.observation.outcome, Outcome::Uncertain);
    assert_eq!(observed.observation.available_at, 100.0);
}

async fn status_not_ok() {
    let observed = finished_with(FinishReply::Failed).await;
    assert_eq!(observed.outcome, Outcome::Uncertain);
    assert_eq!(observed.reason.as_deref(), Some("incomplete_response"));
}

async fn stream_complete() {
    let observed = finished_with(FinishReply::Streamed).await;
    assert_eq!(observed.outcome, Outcome::Complete);
    let plan = observed.plan.expect("the finished stream counts");
    assert_eq!(plan.total_tokens, 5000);
}

async fn ttl_boundary() {
    let clock = TestClock::at(100.0);
    let collector = collector(
        clock.clone(),
        Router::default(),
        ScriptedCounter::new([Some(5000), Some(7000)]),
    );
    let target = target();
    let body = json(r#"{"a": 1}"#);
    assert_eq!(collector.count(&target, &body).await, Some(5000));
    clock.set(3699.999);
    assert_eq!(collector.count(&target, &body).await, Some(5000));
    clock.set(3700.0);
    assert_eq!(collector.count(&target, &body).await, Some(7000));
}

async fn retention_bound() {
    let collector = collector(
        TestClock::at(100.0),
        Router::default(),
        ScriptedCounter::new(std::iter::repeat_n(Some(1), 4097)),
    );
    let target = target();
    fill_counts(&collector, &target).await;
    assert_eq!(collector.counts_len(), 4096);
    let newest = json(r#"{"a": 4096}"#);
    assert_eq!(collector.count(&target, &newest).await, Some(1));
    let oldest = json(r#"{"a": 0}"#);
    assert_eq!(collector.count(&target, &oldest).await, None);
}

async fn negative_count() {
    let collector = collector(
        TestClock::at(100.0),
        Router::default(),
        ScriptedCounter::new([Some(-1)]),
    );
    assert_eq!(collector.count(&target(), &json(r#"{"a": 1}"#)).await, None);
    assert_eq!(collector.counts_len(), 0);
}

async fn zero_count() {
    let collector = collector(
        TestClock::at(100.0),
        Router::default(),
        ScriptedCounter::new([Some(0), Some(9)]),
    );
    assert_eq!(
        collector.count(&target(), &json(r#"{"a": 1}"#)).await,
        Some(0)
    );
    assert_eq!(
        collector.count(&target(), &json(r#"{"a": 1}"#)).await,
        Some(0)
    );
    assert_eq!(collector.counts_len(), 1);
}

async fn count_timeout() {
    tokio::time::pause();
    let collector = Collector::new(
        TestClock::at(100.0),
        router_with_baseline(),
        DelayedCounter::new(Duration::from_millis(3001), 5000),
        Thinking(true),
        Minimum(1024),
    );
    let mut log = BaselineLog::default();
    let world = World::new();
    let route = route();
    collector
        .pre_call(&mut log, &request(&route), &world.resolution())
        .await;
    finish_plain(&collector, &mut log).await;
    let observed = log.observation.expect("the request publishes");
    assert_eq!(observed.observation.outcome, Outcome::Complete);
    assert!(observed.observation.plan.is_none());
    assert_eq!(
        observed.observation.reason.as_deref(),
        Some("token_count_timeout")
    );
}

async fn rising_prefixes() {
    let (collector, mut log) =
        attached(ScriptedCounter::new([Some(5000), Some(6000), Some(7000)])).await;
    finish(
        &collector,
        &mut log,
        FinishReply::Ok,
        TWO_PREFIXES,
        "baseline",
    )
    .await;
    let observed = log.observation.expect("the request publishes");
    assert!(observed.observation.plan.is_none());
    assert_eq!(
        observed.observation.reason.as_deref(),
        Some("inconsistent_prefix_token_count")
    );
}

async fn thinking_unsupported() {
    let collector = Collector::new(
        TestClock::at(100.0),
        router_with_baseline(),
        ScriptedCounter::fixed(5000),
        Thinking(false),
        Minimum(1024),
    );
    let mut log = BaselineLog::default();
    let world = World::new();
    let route = route();
    collector
        .pre_call(&mut log, &request(&route), &world.resolution())
        .await;
    finish(
        &collector,
        &mut log,
        FinishReply::Ok,
        THINKING_BODY,
        "baseline",
    )
    .await;
    let observed = log.observation.expect("the request publishes");
    assert!(observed.observation.plan.is_none());
    assert_eq!(
        observed.observation.reason.as_deref(),
        Some("unsupported_thinking_cache_semantics")
    );
}

async fn zero_cost_unpriced() {
    let deployments = vec![spec(
        "free",
        r#"{"model": "anthropic/free-model"}"#,
        r#"{"id": "free-id"}"#,
    )];
    assert!(resolve(registry(), &deployments, &["free"]).await.is_none());
}

async fn omitted_token_price() {
    let world = World::new();
    let resolution = world.resolution();
    let mut registry = registry();
    omit_haiku_costs(&mut registry);
    assert_null_omitted_prices(&mut registry, &resolution).await;
    assert_zero_prices_resolve(&mut registry, &resolution).await;
}

fn omit_haiku_costs(registry: &mut ModelRegistry) {
    let Some(Json::Object(haiku)) = registry.model_cost.get_mut("claude-haiku-4-5") else {
        panic!("the fixture prices haiku");
    };
    drop(haiku.shift_remove("input_cost_per_token"));
    drop(haiku.shift_remove("output_cost_per_token"));
}

async fn assert_null_omitted_prices(
    registry: &mut ModelRegistry,
    resolution: &ResolutionContext<'_>,
) {
    registry.model_cost.insert(
        "cache-only-deployment".to_owned(),
        Json::Object(object(
            r#"{"base_model": "claude-haiku-4-5", "cache_read_input_token_cost": 0.0000001}"#,
        )),
    );
    let unpriced = deployment_model_info(
        Some("cache-only-deployment"),
        "anthropic/claude-haiku-4-5",
        registry,
        &CostMapInfo,
        resolution,
    )
    .await
    .expect("the deployment still resolves");
    assert_eq!(unpriced.get("input_cost_per_token"), Some(&Json::Null));
    assert_eq!(unpriced.get("output_cost_per_token"), Some(&Json::Null));
}

async fn assert_zero_prices_resolve(
    registry: &mut ModelRegistry,
    resolution: &ResolutionContext<'_>,
) {
    registry.model_cost.insert(
        "priced-deployment".to_owned(),
        Json::Object(object(
            r#"{"input_cost_per_token": 0, "output_cost_per_token": 0}"#,
        )),
    );
    let priced = deployment_model_info(
        Some("priced-deployment"),
        "anthropic/claude-haiku-4-5",
        registry,
        &CostMapInfo,
        resolution,
    )
    .await
    .expect("the deployment still resolves");
    assert!(!matches!(
        priced.get("input_cost_per_token"),
        Some(Json::Null)
    ));
}
