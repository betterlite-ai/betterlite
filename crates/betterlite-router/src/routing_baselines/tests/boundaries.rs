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
use rstest::rstest;
use secrecy::SecretString;
use tokio::task::JoinSet;
use url::Url;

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
        Boundary::SessionAtLimit => {
            assert!(with_session(&"s".repeat(256)).await.context.is_some());
        }
        Boundary::SessionTooLong => {
            assert!(with_session(&"s".repeat(257)).await.context.is_none());
        }
        Boundary::EmptyCallerHash => {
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
        Boundary::AvailableAtStart => {
            assert_eq!(
                finalized(90.0)
                    .await
                    .observation
                    .map(|observed| observed.observation.outcome),
                Some(Outcome::Complete)
            );
        }
        Boundary::AvailableBeforeStart => {
            let observed = finalized(89.9)
                .await
                .observation
                .expect("the attempt publishes");
            assert_eq!(observed.observation.outcome, Outcome::Uncertain);
            assert_eq!(observed.observation.available_at, 100.0);
        }
        Boundary::AvailableAfterNow => {
            let observed = finalized(100.1)
                .await
                .observation
                .expect("the attempt publishes");
            assert_eq!(observed.observation.outcome, Outcome::Uncertain);
            assert_eq!(observed.observation.available_at, 100.0);
        }
        Boundary::StatusNotOk => {
            let observed = finished_with(500, false, false).await;
            assert_eq!(observed.outcome, Outcome::Uncertain);
            assert_eq!(observed.reason.as_deref(), Some("incomplete_response"));
        }
        Boundary::StreamComplete => {
            let observed = finished_with(200, true, true).await;
            assert_eq!(observed.outcome, Outcome::Complete);
            let plan = observed.plan.expect("the finished stream counts");
            assert_eq!(plan.total_tokens, 5000);
        }
        Boundary::TtlBoundary => {
            let clock = TestClock::at(100.0);
            let collector = collector(
                clock.clone(),
                Router::default(),
                ScriptedCounter::new([Some(5000), Some(7000)]),
            );
            let target = target();
            let body = object(r#"{"a": 1}"#);
            assert_eq!(collector.count(&target, &body).await, Some(5000));
            clock.set(3699.999);
            assert_eq!(collector.count(&target, &body).await, Some(5000));
            clock.set(3700.0);
            assert_eq!(collector.count(&target, &body).await, Some(7000));
        }
        Boundary::RetentionBound => {
            let collector = collector(
                TestClock::at(100.0),
                Router::default(),
                ScriptedCounter::new(std::iter::repeat_n(Some(1), 4097)),
            );
            let target = target();
            fill_counts(&collector, &target).await;
            assert_eq!(collector.counts_len(), 4096);
            let newest = object(r#"{"a": 4096}"#);
            assert_eq!(collector.count(&target, &newest).await, Some(1));
            let oldest = object(r#"{"a": 0}"#);
            assert_eq!(collector.count(&target, &oldest).await, None);
        }
        Boundary::NegativeCount => {
            let collector = collector(
                TestClock::at(100.0),
                Router::default(),
                ScriptedCounter::new([Some(-1)]),
            );
            assert_eq!(
                collector.count(&target(), &object(r#"{"a": 1}"#)).await,
                None
            );
            assert_eq!(collector.counts_len(), 0);
        }
        Boundary::ZeroCount => {
            let collector = collector(
                TestClock::at(100.0),
                Router::default(),
                ScriptedCounter::new([Some(0), Some(9)]),
            );
            assert_eq!(
                collector.count(&target(), &object(r#"{"a": 1}"#)).await,
                Some(0)
            );
            assert_eq!(
                collector.count(&target(), &object(r#"{"a": 1}"#)).await,
                Some(0)
            );
            assert_eq!(collector.counts_len(), 1);
        }
        Boundary::CountTimeout => {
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
        Boundary::RisingPrefixes => {
            let (collector, mut log) =
                attached(ScriptedCounter::new([Some(5000), Some(6000), Some(7000)])).await;
            finish(
                &collector,
                &mut log,
                200,
                false,
                false,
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
        Boundary::ThinkingUnsupported => {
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
                200,
                false,
                false,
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
        Boundary::ZeroCostUnpriced => {
            let deployments = vec![spec(
                "free",
                r#"{"model": "anthropic/free-model"}"#,
                r#"{"id": "free-id"}"#,
            )];
            assert!(resolve(registry(), &deployments, &["free"]).await.is_none());
        }
        Boundary::OmittedTokenPrice => {
            let world = World::new();
            let resolution = world.resolution();
            let mut registry = registry();
            let Some(Json::Object(haiku)) = registry.model_cost.get_mut("claude-haiku-4-5") else {
                panic!("the fixture prices haiku");
            };
            drop(haiku.shift_remove("input_cost_per_token"));
            drop(haiku.shift_remove("output_cost_per_token"));
            registry.model_cost.insert(
                "cache-only-deployment".to_owned(),
                Json::Object(object(
                    r#"{"base_model": "claude-haiku-4-5", "cache_read_input_token_cost": 0.0000001}"#,
                )),
            );
            let unpriced = deployment_model_info(
                Some("cache-only-deployment"),
                "anthropic/claude-haiku-4-5",
                &mut registry,
                &CostMapInfo,
                &resolution,
            )
            .await
            .expect("the deployment still resolves");
            assert_eq!(unpriced.get("input_cost_per_token"), Some(&Json::Null));
            assert_eq!(unpriced.get("output_cost_per_token"), Some(&Json::Null));
            registry.model_cost.insert(
                "priced-deployment".to_owned(),
                Json::Object(object(
                    r#"{"input_cost_per_token": 0, "output_cost_per_token": 0}"#,
                )),
            );
            let priced = deployment_model_info(
                Some("priced-deployment"),
                "anthropic/claude-haiku-4-5",
                &mut registry,
                &CostMapInfo,
                &resolution,
            )
            .await
            .expect("the deployment still resolves");
            assert!(!matches!(
                priced.get("input_cost_per_token"),
                Some(Json::Null)
            ));
        }
        Boundary::TieKeepsLargerName => {
            let mut registry = registry();
            registry.model_cost.insert(
                "alpha-id".to_owned(),
                Json::Object(object(
                    r#"{"input_cost_per_token": 0.000005, "output_cost_per_token": 0.000025,
                        "cache_read_input_token_cost": 0.0000005,
                        "cache_creation_input_token_cost": 0.00000625}"#,
                )),
            );
            let deployments = vec![
                spec(
                    "alpha",
                    r#"{"model": "anthropic/claude-haiku-4-5"}"#,
                    r#"{"id": "alpha-id"}"#,
                ),
                spec(
                    "zeta",
                    r#"{"model": "anthropic/claude-opus-5"}"#,
                    r#"{"id": "zeta-id"}"#,
                ),
            ];
            let picked = resolve(registry, &deployments, &["alpha", "zeta"]).await;
            assert_eq!(
                picked,
                Some(Baseline {
                    model: "anthropic/claude-opus-5".to_owned(),
                    deployment_id: Some("zeta-id".to_owned()),
                })
            );
        }
        Boundary::TieKeepsLargerDeployment => {
            let deployments = vec![
                spec(
                    "opus",
                    r#"{"model": "anthropic/claude-opus-5"}"#,
                    r#"{"id": "alpha-id"}"#,
                ),
                spec(
                    "opus",
                    r#"{"model": "anthropic/claude-opus-5"}"#,
                    r#"{"id": "zeta-id"}"#,
                ),
            ];
            let picked = resolve(registry(), &deployments, &["opus"]).await;
            assert_eq!(
                picked.map(|found| found.deployment_id),
                Some(Some("zeta-id".to_owned()))
            );
        }
        Boundary::TieMissingDeployment => {
            let deployments = vec![spec(
                "opus",
                r#"{"model": "anthropic/claude-opus-5"}"#,
                r#"{"id": "opus-id"}"#,
            )];
            let picked = resolve(
                registry(),
                &deployments,
                &["anthropic/claude-opus-5", "opus"],
            )
            .await;
            assert_eq!(
                picked,
                Some(Baseline {
                    model: "anthropic/claude-opus-5".to_owned(),
                    deployment_id: Some("opus-id".to_owned()),
                })
            );
        }
        Boundary::HardestTierSkipsEmpty => {
            let mut pools = std::collections::BTreeMap::new();
            pools.insert("COMPLEX".to_owned(), TierPool::Pool(Vec::new()));
            pools.insert(
                "MEDIUM".to_owned(),
                TierPool::Pool(vec![TierModelEntry {
                    model_name: "sonnet".to_owned(),
                    params: IndexMap::new(),
                }]),
            );
            let set = TierSet {
                definitions: None,
                pools,
                labels: std::collections::BTreeMap::new(),
                non_reasoning: false,
                fallback: None,
            };
            assert_eq!(hardest_tier_models(&set), vec!["sonnet".to_owned()]);
            assert!(
                hardest_tier_models(&TierSet {
                    pools: std::collections::BTreeMap::new(),
                    ..set
                })
                .is_empty()
            );
        }
        Boundary::RecipientUrl => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            let url = Url::parse("https://example.test/v1/messages").expect("the url parses");
            let headers = headers();
            let usage = usage(CACHED_USAGE);
            collector
                .finalize(
                    &mut log,
                    &event(
                        WireRequest {
                            headers: &headers,
                            url: &url,
                        },
                        &usage,
                        BODY,
                    ),
                )
                .await;
            let observed = log.observation.expect("the request publishes");
            assert_eq!(observed.observation.outcome, Outcome::Uncertain);
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("unsupported_baseline_recipient")
            );
        }
        Boundary::RecipientKey => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            let url = Url::parse(MESSAGES_URL).expect("the url parses");
            let mut headers = headers();
            headers.insert("x-api-key", http::HeaderValue::from_static("another-key"));
            let usage = usage(CACHED_USAGE);
            collector
                .finalize(
                    &mut log,
                    &event(
                        WireRequest {
                            headers: &headers,
                            url: &url,
                        },
                        &usage,
                        BODY,
                    ),
                )
                .await;
            let observed = log.observation.expect("the request publishes");
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("unsupported_baseline_recipient")
            );
        }
        Boundary::BodyNotObject => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            finish(
                &collector, &mut log, 200, false, false, "[1, 2]", "baseline",
            )
            .await;
            let observed = log.observation.expect("the attempt publishes");
            assert_eq!(observed.observation.outcome, Outcome::Uncertain);
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("observation_unavailable")
            );
            let (invalidated_collector, mut invalidated_log) =
                attached(ScriptedCounter::fixed(5000)).await;
            invalidated_collector.invalidate(&mut invalidated_log, "canceled_by_client");
            finish(
                &invalidated_collector,
                &mut invalidated_log,
                200,
                false,
                false,
                "[1, 2]",
                "baseline",
            )
            .await;
            let canceled = invalidated_log.observation.expect("the attempt publishes");
            assert_eq!(canceled.observation.outcome, Outcome::Uncertain);
            assert_eq!(
                canceled.observation.reason.as_deref(),
                Some("canceled_by_client")
            );
            let (failed_collector, mut failed_log) = attached(ScriptedCounter::fixed(5000)).await;
            finish(
                &failed_collector,
                &mut failed_log,
                500,
                false,
                false,
                "[1, 2]",
                "baseline",
            )
            .await;
            let incomplete = failed_log.observation.expect("the attempt publishes");
            assert_eq!(incomplete.observation.outcome, Outcome::Uncertain);
            assert_eq!(
                incomplete.observation.reason.as_deref(),
                Some("incomplete_response")
            );
        }
        Boundary::TwoBreakpoints => {
            let (collector, mut log) =
                attached(ScriptedCounter::new([Some(6000), Some(5000), Some(5000)])).await;
            finish(
                &collector,
                &mut log,
                200,
                false,
                false,
                TWO_PREFIXES,
                "baseline",
            )
            .await;
            let observed = log.observation.expect("the request publishes");
            let plan = observed.observation.plan.expect("both prefixes count");
            assert_eq!(plan.total_tokens, 6000);
            assert_eq!(plan.breakpoints.len(), 2);
            assert_eq!(plan.breakpoints[0].prefix_tokens, 5000);
        }
        Boundary::ApiKeyScope => {
            let collector = collector(
                TestClock::at(100.0),
                Router::default(),
                ScriptedCounter::fixed(5000),
            );
            let first = target();
            let second = NativePredictionTarget {
                model: first.model.clone(),
                api_key: SecretString::from("another-key"),
                api_base: first.api_base.clone(),
            };
            let body = object(r#"{"a": 1}"#);
            assert_eq!(collector.count(&first, &body).await, Some(5000));
            assert_eq!(collector.count(&second, &body).await, Some(5000));
            assert_eq!(collector.counts_len(), 2);
        }
        Boundary::ExpiredCountsArePruned => {
            let clock = TestClock::at(100.0);
            let collector = collector(
                clock.clone(),
                Router::default(),
                ScriptedCounter::new([Some(5000), Some(7000)]),
            );
            let target = target();
            let first = object(r#"{"a": 1}"#);
            assert_eq!(collector.count(&target, &first).await, Some(5000));
            clock.set(3700.0);
            let second = object(r#"{"a": 2}"#);
            assert_eq!(collector.count(&target, &second).await, Some(7000));
            assert_eq!(collector.counts_len(), 1);
        }
        Boundary::ImplicitCacheDetails => {
            assert_eq!(
                implicit_reason(r#"{"cached_tokens": 100, "cache_creation_tokens": 0}"#)
                    .await
                    .as_deref(),
                Some("implicit_cache_without_breakpoints")
            );
        }
        Boundary::InvalidatedAttemptStaysUncertain => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            collector.invalidate(&mut log, "canceled_by_client");
            finish(&collector, &mut log, 200, false, false, BODY, "baseline").await;
            let observed = log.observation.expect("the attempt publishes");
            assert_eq!(observed.observation.outcome, Outcome::Uncertain);
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("canceled_by_client")
            );
        }
        Boundary::EmptyBaseModelFallsBack => {
            let deployments = vec![spec(
                "group",
                r#"{"model": "anthropic/claude-opus-5"}"#,
                r#"{"id": "deployment", "base_model": ""}"#,
            )];
            let world = World::new();
            assert_eq!(
                models_in(&deployments, "group", &world.resolution()),
                vec![Baseline {
                    model: "anthropic/claude-opus-5".to_owned(),
                    deployment_id: Some("deployment".to_owned()),
                }]
            );
        }
        Boundary::BaseModelPricing => {
            let world = World::new();
            let resolution = world.resolution();
            let mut alias = registry();
            alias.model_cost.insert(
                "alias-deployment".to_owned(),
                Json::Object(object(
                    r#"{"base_model": "claude-opus-5", "input_cost_per_token": 0.001}"#,
                )),
            );
            let merged = deployment_model_info(
                Some("alias-deployment"),
                "anthropic/claude-alias-5",
                &mut alias,
                &CostMapInfo,
                &resolution,
            )
            .await
            .expect("the alias deployment resolves");
            let output = json("0.000025");
            let creation = json("0.00000625");
            assert_eq!(merged.get("output_cost_per_token"), Some(&output));
            assert_eq!(
                merged.get("cache_creation_input_token_cost"),
                Some(&creation)
            );
            let mut empty_registry = registry();
            empty_registry.model_cost.insert(
                "empty-deployment".to_owned(),
                Json::Object(object(
                    r#"{"base_model": "", "input_cost_per_token": 0.001}"#,
                )),
            );
            let empty = deployment_model_info(
                Some("empty-deployment"),
                "anthropic/claude-alias-5",
                &mut empty_registry,
                &EmptyLookup,
                &resolution,
            )
            .await
            .expect("the empty base deployment resolves");
            assert!(!empty.contains_key("source"));
        }
        Boundary::ReferenceRequestCacheCreation => {
            let info = object(
                r#"{"litellm_provider": "anthropic", "input_cost_per_token": 0, "output_cost_per_token": 0, "cache_creation_input_token_cost": 0.01}"#,
            );
            let cost = reference_cost(
                &info,
                "claude-opus-5",
                "anthropic",
                &Prices::new(),
                &database(),
                moment(),
            );
            assert!(cost.is_some());
        }
        Boundary::ImplicitCacheCreationDetails => {
            assert_eq!(
                implicit_reason(r#"{"cached_tokens": 100, "cache_creation_tokens": 100}"#)
                    .await
                    .as_deref(),
                Some("implicit_cache_without_breakpoints")
            );
        }
        Boundary::SessionUnicodeAtLimit => {
            assert!(with_session(&"é".repeat(256)).await.context.is_some());
        }
        Boundary::SessionUnicodeTooLong => {
            assert!(with_session(&"é".repeat(257)).await.context.is_none());
        }
        Boundary::CountBelowTimeout => {
            tokio::time::pause();
            let collector = Collector::new(
                TestClock::at(100.0),
                router_with_baseline(),
                DelayedCounter::new(Duration::from_millis(2999), 5000),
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
            let plan = observed.observation.plan.expect("the plan counts");
            assert_eq!(plan.total_tokens, 5000);
            assert!(observed.observation.reason.is_none());
        }
        Boundary::CountUsesDeploymentApiBase => {
            let counter = ScriptedCounter::fixed(5000);
            let mut router = router_with_baseline();
            let Some(deployment) = router.deployments.first_mut() else {
                panic!("the router has a baseline deployment");
            };
            deployment.litellm_params.insert(
                "api_base".to_owned(),
                Json::Text("https://proxy.example".to_owned()),
            );
            let collector = collector(TestClock::at(100.0), router, counter.clone());
            let mut log = BaselineLog::default();
            let world = World::new();
            let route = route();
            collector
                .pre_call(&mut log, &request(&route), &world.resolution())
                .await;
            let url =
                Url::parse("https://proxy.example/v1/messages").expect("the messages url parses");
            let headers = headers();
            let usage = usage(CACHED_USAGE);
            let event = event(
                WireRequest {
                    headers: &headers,
                    url: &url,
                },
                &usage,
                BODY,
            );
            collector.finalize(&mut log, &event).await;
            let observed = log.observation.expect("the request publishes");
            assert_eq!(observed.observation.outcome, Outcome::Complete);
            assert_eq!(
                observed
                    .observation
                    .plan
                    .expect("the plan counts")
                    .total_tokens,
                5000
            );
            let bases = counter.api_bases();
            assert!(!bases.is_empty());
            assert!(
                bases
                    .iter()
                    .all(|base| base.as_str() == "https://proxy.example")
            );
        }
        Boundary::CountSlots => {
            tokio::time::pause();
            let counter = BlockingCounter::new();
            let collector = Arc::new(Collector::new(
                TestClock::at(100.0),
                Router::default(),
                counter.clone(),
                Thinking(true),
                Minimum(1024),
            ));
            let mut tasks = spawn_counts(&collector, &target());
            assert!(counter.wait_for(8).await);
            assert_eq!(counter.entered(), 8);
            assert!(!counter.wait_for(9).await);
            counter.release(1);
            assert!(counter.wait_for(9).await);
            counter.release(8);
            let results = tasks.join_all().await;
            assert!(
                results
                    .into_iter()
                    .all(|result| result.expect("the count task finishes") == Some(1))
            );
        }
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
            let body = object(&format!(r#"{{"a": {index}}}"#));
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
    for index in 0..4097 {
        let body = object(&format!(r#"{{"a": {index}}}"#));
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

async fn finish<C, R, T, S, M>(
    collector: &Collector<C, R, T, S, M>,
    log: &mut BaselineLog,
    status_code: u16,
    stream: bool,
    prompt_cache_response_complete: bool,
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
    event.status_code = status_code;
    event.stream = stream;
    event.prompt_cache_response_complete = prompt_cache_response_complete;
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

async fn finished_with(
    status_code: u16,
    stream: bool,
    prompt_cache_response_complete: bool,
) -> BaselineObservation {
    let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
    finish(
        &collector,
        &mut log,
        status_code,
        stream,
        prompt_cache_response_complete,
        BODY,
        "baseline",
    )
    .await;
    log.observation.expect("the attempt publishes").observation
}
