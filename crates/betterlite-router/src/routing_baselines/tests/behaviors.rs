use betterlite_core::routes::CallType;
use betterlite_models::baseline_history::model::Outcome;
use rstest::rstest;
use url::Url;

use super::support::{
    BASELINE_INFO, BODY, CACHED_USAGE, MESSAGES_URL, Router, ScriptedCounter, TWO_PREFIXES,
    TestClock, TestCollector, World, collector, event, headers, json, object, registry, request,
    resolve, route, router_with_baseline, spec, usage,
};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::routing_baselines::baseline::{
    Baseline, PinnedSavingsBaseline, canonical_model, hardest_tier_models, models_in,
};
use crate::routing_baselines::collector::{BaselineLog, CacheHit, PreCallRequest, RouteStamp};
use crate::routing_baselines::digest::canonical_sha256;
use crate::tier_definitions::model::{TierDefinition, TierModelEntry, TierPool, TierSet};
use indexmap::IndexMap;

#[derive(Clone, Copy)]
enum Behavior {
    QualifiesBareName,
    KeepsQualifiedName,
    HonoursDeclaredProvider,
    EmptyNameHasNoProvider,
    AuthenticatingProviders,
    GroupResolvesDeployments,
    PooledGroupKeepsEveryDeployment,
    UnknownGroupIsAModel,
    HardestTierPriciest,
    DeploymentPriceBeatsPublicRate,
    BaseModelFromModelInfo,
    BaseModelFromParams,
    AzureDeploymentWins,
    UnpricedCandidateIgnored,
    NothingPriceable,
    NoGroups,
    HardestConfiguredBuiltInTier,
    CustomTiersUseEveryPool,
    PinnedDerivedOnce,
    PinnedOffWhenDisabled,
    PinnedKeepsNone,
    CaptureComplete,
    CaptureMarksDifferentModel,
    CountFailureIsUnavailable,
    RetryInvalidatesAttempt,
    CacheHitObservation,
    UnsupportedTargetReason,
    UnsupportedHeaders,
    ImplicitCache,
    ForgedScopeIgnored,
    InternalCallIgnored,
    SessionFallback,
    CountMemoScope,
    IncompleteStream,
    DigestMatchesPythonJson,
    ChatCompletionCallIgnored,
    ScopeSeparatesInputs,
}

#[rstest]
#[case::qualifies_bare_name(Behavior::QualifiesBareName)]
#[case::keeps_qualified_name(Behavior::KeepsQualifiedName)]
#[case::honours_declared_provider(Behavior::HonoursDeclaredProvider)]
#[case::empty_name_has_no_provider(Behavior::EmptyNameHasNoProvider)]
#[case::authenticating_providers(Behavior::AuthenticatingProviders)]
#[case::group_resolves_deployments(Behavior::GroupResolvesDeployments)]
#[case::pooled_group_keeps_every_deployment(Behavior::PooledGroupKeepsEveryDeployment)]
#[case::unknown_group_is_a_model(Behavior::UnknownGroupIsAModel)]
#[case::hardest_tier_priciest(Behavior::HardestTierPriciest)]
#[case::deployment_price_beats_public_rate(Behavior::DeploymentPriceBeatsPublicRate)]
#[case::base_model_from_model_info(Behavior::BaseModelFromModelInfo)]
#[case::base_model_from_params(Behavior::BaseModelFromParams)]
#[case::azure_deployment_wins(Behavior::AzureDeploymentWins)]
#[case::unpriced_candidate_ignored(Behavior::UnpricedCandidateIgnored)]
#[case::nothing_priceable(Behavior::NothingPriceable)]
#[case::no_groups(Behavior::NoGroups)]
#[case::hardest_configured_built_in_tier(Behavior::HardestConfiguredBuiltInTier)]
#[case::custom_tiers_use_every_pool(Behavior::CustomTiersUseEveryPool)]
#[case::pinned_derived_once(Behavior::PinnedDerivedOnce)]
#[case::pinned_off_when_disabled(Behavior::PinnedOffWhenDisabled)]
#[case::pinned_keeps_none(Behavior::PinnedKeepsNone)]
#[case::capture_complete(Behavior::CaptureComplete)]
#[case::capture_marks_different_model(Behavior::CaptureMarksDifferentModel)]
#[case::count_failure_is_unavailable(Behavior::CountFailureIsUnavailable)]
#[case::retry_invalidates_attempt(Behavior::RetryInvalidatesAttempt)]
#[case::cache_hit_observation(Behavior::CacheHitObservation)]
#[case::unsupported_target_reason(Behavior::UnsupportedTargetReason)]
#[case::unsupported_headers(Behavior::UnsupportedHeaders)]
#[case::implicit_cache(Behavior::ImplicitCache)]
#[case::forged_scope_ignored(Behavior::ForgedScopeIgnored)]
#[case::internal_call_ignored(Behavior::InternalCallIgnored)]
#[case::session_fallback(Behavior::SessionFallback)]
#[case::count_memo_scope(Behavior::CountMemoScope)]
#[case::incomplete_stream(Behavior::IncompleteStream)]
#[case::digest_matches_python_json(Behavior::DigestMatchesPythonJson)]
#[case::chat_completion_call_ignored(Behavior::ChatCompletionCallIgnored)]
#[case::scope_separates_inputs(Behavior::ScopeSeparatesInputs)]
#[tokio::test]
async fn routing_baselines_behaviors(#[case] behavior: Behavior) {
    match behavior {
        Behavior::QualifiesBareName => {
            let world = World::new();
            assert_eq!(
                canonical_model("claude-opus-5", None, &world.resolution()),
                Some("anthropic/claude-opus-5".to_owned())
            );
        }
        Behavior::KeepsQualifiedName => {
            let world = World::new();
            assert_eq!(
                canonical_model("anthropic/claude-opus-5", None, &world.resolution()),
                Some("anthropic/claude-opus-5".to_owned())
            );
        }
        Behavior::HonoursDeclaredProvider => {
            let world = World::new();
            assert_eq!(
                canonical_model("claude-opus-5", Some("openai"), &world.resolution()),
                Some("openai/claude-opus-5".to_owned())
            );
        }
        Behavior::EmptyNameHasNoProvider => {
            let world = World::new();
            assert_eq!(canonical_model("", None, &world.resolution()), None);
        }
        Behavior::AuthenticatingProviders => {
            let world = World::new();
            let resolution = world.resolution();
            assert_eq!(
                canonical_model("github_copilot/gpt-4o", None, &resolution),
                Some("github_copilot/gpt-4o".to_owned())
            );
            assert_eq!(
                canonical_model("chatgpt/gpt-5", None, &resolution),
                Some("chatgpt/gpt-5".to_owned())
            );
            assert_eq!(
                canonical_model("gpt-4o", Some("github_copilot"), &resolution),
                Some("github_copilot/gpt-4o".to_owned())
            );
        }
        Behavior::GroupResolvesDeployments => {
            let deployments = parent();
            let world = World::new();
            let found = models_in(&deployments, "cheap", &world.resolution());
            assert_eq!(
                found,
                vec![baseline("anthropic/claude-haiku-4-5", Some("cheap-id"))]
            );
        }
        Behavior::PooledGroupKeepsEveryDeployment => {
            let deployments = parent();
            let world = World::new();
            let found = models_in(&deployments, "pool", &world.resolution());
            assert_eq!(found.len(), 2);
        }
        Behavior::UnknownGroupIsAModel => {
            let deployments = parent();
            let world = World::new();
            let found = models_in(&deployments, "claude-opus-5", &world.resolution());
            assert_eq!(found, vec![baseline("anthropic/claude-opus-5", None)]);
        }
        Behavior::HardestTierPriciest => {
            let picked = resolve(registry(), &parent(), &["cheap", "top"]).await;
            assert_eq!(
                picked.map(|found| found.model),
                Some("anthropic/claude-opus-5".to_owned())
            );
        }
        Behavior::DeploymentPriceBeatsPublicRate => {
            let mut registry = registry();
            registry.model_cost.insert(
                "cheap-deployment".to_owned(),
                betterlite_models::decisions::Json::Object(object(
                    r#"{"input_cost_per_token": 0.001, "output_cost_per_token": 0.002,
                        "cache_read_input_token_cost": 0.0000001,
                        "cache_creation_input_token_cost": 0.00000125}"#,
                )),
            );
            let deployments = vec![
                spec(
                    "cheap",
                    r#"{"model": "anthropic/claude-haiku-4-5"}"#,
                    r#"{"id": "cheap-deployment"}"#,
                ),
                spec(
                    "top",
                    r#"{"model": "anthropic/claude-opus-5"}"#,
                    r#"{"id": "top-deployment"}"#,
                ),
            ];
            let picked = resolve(registry, &deployments, &["cheap", "top"]).await;
            assert_eq!(
                picked.map(|found| found.model),
                Some("anthropic/claude-haiku-4-5".to_owned())
            );
        }
        Behavior::BaseModelFromModelInfo => {
            let deployments = vec![spec(
                "big",
                r#"{"model": "azure/my-gpt5-deployment"}"#,
                r#"{"id": "big-deployment", "base_model": "azure/gpt-4.1"}"#,
            )];
            let world = World::new();
            let found = models_in(&deployments, "big", &world.resolution());
            assert_eq!(
                found,
                vec![baseline("azure/gpt-4.1", Some("big-deployment"))]
            );
        }
        Behavior::BaseModelFromParams => {
            let deployments = vec![spec(
                "big",
                r#"{"model": "azure/my-gpt5-deployment", "base_model": "azure/gpt-4.1"}"#,
                r#"{"id": "big-deployment"}"#,
            )];
            let world = World::new();
            let found = models_in(&deployments, "big", &world.resolution());
            assert_eq!(
                found,
                vec![baseline("azure/gpt-4.1", Some("big-deployment"))]
            );
        }
        Behavior::AzureDeploymentWins => {
            let deployments = vec![
                spec(
                    "cheap",
                    r#"{"model": "anthropic/claude-haiku-4-5"}"#,
                    r#"{"id": "c"}"#,
                ),
                spec(
                    "big",
                    r#"{"model": "azure/my-gpt5-deployment"}"#,
                    r#"{"id": "b", "base_model": "azure/gpt-4.1"}"#,
                ),
            ];
            let picked = resolve(registry(), &deployments, &["cheap", "big"]).await;
            assert_eq!(
                picked.map(|found| found.model),
                Some("azure/gpt-4.1".to_owned())
            );
        }
        Behavior::UnpricedCandidateIgnored => {
            let deployments = vec![
                spec(
                    "missing",
                    r#"{"model": "not-a-real-model-anywhere"}"#,
                    r#"{"id": "m"}"#,
                ),
                spec(
                    "cheap",
                    r#"{"model": "anthropic/claude-haiku-4-5"}"#,
                    r#"{"id": "c"}"#,
                ),
            ];
            let picked = resolve(registry(), &deployments, &["missing", "cheap"]).await;
            assert_eq!(
                picked.map(|found| found.model),
                Some("anthropic/claude-haiku-4-5".to_owned())
            );
        }
        Behavior::NothingPriceable => {
            let deployments = vec![spec(
                "missing",
                r#"{"model": "not-a-real-model-anywhere"}"#,
                r#"{"id": "m"}"#,
            )];
            assert!(
                resolve(registry(), &deployments, &["missing"])
                    .await
                    .is_none()
            );
        }
        Behavior::NoGroups => {
            assert!(resolve(registry(), &parent(), &[]).await.is_none());
        }
        Behavior::HardestConfiguredBuiltInTier => {
            let set = tier_set(
                None,
                &[
                    ("SIMPLE", vec!["sonnet"]),
                    ("MEDIUM", vec!["sonnet"]),
                    ("COMPLEX", vec!["opus"]),
                ],
            );
            assert_eq!(hardest_tier_models(&set), vec!["opus".to_owned()]);
        }
        Behavior::CustomTiersUseEveryPool => {
            let definitions = vec![
                TierDefinition {
                    name: "CUSTOM_A".to_owned(),
                    description: None,
                },
                TierDefinition {
                    name: "CUSTOM_B".to_owned(),
                    description: None,
                },
            ];
            let set = tier_set(
                Some(definitions),
                &[
                    ("CUSTOM_A", vec!["m1", "m2"]),
                    ("CUSTOM_B", vec!["m2", "m3"]),
                ],
            );
            assert_eq!(
                hardest_tier_models(&set),
                vec!["m1".to_owned(), "m2".to_owned(), "m3".to_owned()]
            );
        }
        Behavior::PinnedDerivedOnce => {
            let mut pinned = PinnedSavingsBaseline::new(true);
            let first = pinned
                .value(std::future::ready(Some(baseline(
                    "anthropic/claude-opus-5",
                    None,
                ))))
                .await;
            let second = pinned
                .value(std::future::ready(Some(baseline(
                    "anthropic/claude-haiku-4-5",
                    None,
                ))))
                .await;
            assert_eq!(first, second);
            assert_eq!(
                second.map(|found| found.model),
                Some("anthropic/claude-opus-5".to_owned())
            );
        }
        Behavior::PinnedOffWhenDisabled => {
            let mut pinned = PinnedSavingsBaseline::new(false);
            let value = pinned
                .value(std::future::ready(Some(baseline(
                    "anthropic/claude-opus-5",
                    None,
                ))))
                .await;
            assert!(value.is_none());
        }
        Behavior::PinnedKeepsNone => {
            let mut pinned = PinnedSavingsBaseline::new(true);
            assert!(pinned.value(std::future::ready(None)).await.is_none());
            let later = pinned
                .value(std::future::ready(Some(baseline(
                    "anthropic/claude-opus-5",
                    None,
                ))))
                .await;
            assert!(later.is_none());
        }
        Behavior::CaptureComplete => {
            let log = finished(ScriptedCounter::fixed(5000)).await;
            let observed = log
                .observation
                .expect("the completed request publishes an observation");
            assert_eq!(observed.observation.outcome, Outcome::Complete);
            assert!(observed.observation.baseline_equivalent);
            assert_eq!(observed.model, "claude-opus-5");
            assert_eq!(observed.session_id, "baseline-session");
            assert_eq!(observed.api_key_hash, "caller-hash");
            assert!(observed.scope.starts_with("autorouter-baseline:v3:"));
            let plan = observed.observation.plan.expect("the plan counts the body");
            assert_eq!(plan.total_tokens, 5000);
            assert_eq!(observed.observation.minimum_cache_tokens, 1024);
            assert!(observed.observation.reason.is_none());
            assert!(observed.observation.usage.is_some());
        }
        Behavior::CaptureMarksDifferentModel => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
            let headers = headers();
            let usage = usage(CACHED_USAGE);
            let mut event = event(
                betterlite_anthropic::cache_prediction_targets::target::WireRequest {
                    headers: &headers,
                    url: &url,
                },
                &usage,
                BODY,
            );
            event.router_model_id = Some("selected");
            collector.finalize(&mut log, &event).await;
            let observed = log
                .observation
                .expect("the request publishes an observation");
            assert_eq!(observed.observation.outcome, Outcome::Complete);
            assert!(!observed.observation.baseline_equivalent);
        }
        Behavior::CountFailureIsUnavailable => {
            let log = finished(ScriptedCounter::new([None])).await;
            let observed = log.observation.expect("a failed count still publishes");
            assert!(observed.observation.baseline_equivalent);
            assert!(observed.observation.plan.is_none());
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("token_count_unavailable")
            );
        }
        Behavior::RetryInvalidatesAttempt => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            let world = World::new();
            let route = route();
            collector
                .pre_call(&mut log, &request(&route), &world.resolution())
                .await;
            let observed = log.observation.expect("the retried attempt is retired");
            assert_eq!(observed.observation.outcome, Outcome::Uncertain);
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("retried_request")
            );
        }
        Behavior::CacheHitObservation => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
            let headers = headers();
            let usage = usage(CACHED_USAGE);
            let mut event = event(
                betterlite_anthropic::cache_prediction_targets::target::WireRequest {
                    headers: &headers,
                    url: &url,
                },
                &usage,
                BODY,
            );
            event.cache_hit = CacheHit(true);
            collector.finalize(&mut log, &event).await;
            let observed = log.observation.expect("the cache hit publishes");
            assert_eq!(observed.observation.outcome, Outcome::ResponseCache);
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("response_cache_hit")
            );
        }
        Behavior::UnsupportedTargetReason => {
            let router = Router {
                deployments: vec![spec(
                    "opus",
                    r#"{"model": "anthropic/claude-opus-5", "api_key": "test-selected", "extra_headers": {}}"#,
                    BASELINE_INFO,
                )],
                prices: std::collections::BTreeMap::new(),
            };
            let collector = collector(TestClock::at(100.0), router, ScriptedCounter::fixed(5000));
            let mut log = BaselineLog::default();
            let world = World::new();
            let route = route();
            collector
                .pre_call(&mut log, &request(&route), &world.resolution())
                .await;
            let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
            let headers = headers();
            let usage = usage(CACHED_USAGE);
            let event = event(
                betterlite_anthropic::cache_prediction_targets::target::WireRequest {
                    headers: &headers,
                    url: &url,
                },
                &usage,
                BODY,
            );
            collector.finalize(&mut log, &event).await;
            let observed = log.observation.expect("the unsupported target publishes");
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("unsupported_deployment_configuration")
            );
        }
        Behavior::UnsupportedHeaders => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
            let mut headers = headers();
            headers.insert("anthropic-beta", http::HeaderValue::from_static("x"));
            let usage = usage(CACHED_USAGE);
            let event = event(
                betterlite_anthropic::cache_prediction_targets::target::WireRequest {
                    headers: &headers,
                    url: &url,
                },
                &usage,
                BODY,
            );
            collector.finalize(&mut log, &event).await;
            let observed = log.observation.expect("the request publishes");
            assert!(observed.observation.plan.is_none());
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("unsupported_request_headers")
            );
        }
        Behavior::ImplicitCache => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
            let headers = headers();
            let usage = usage(CACHED_USAGE);
            let event = event(
                betterlite_anthropic::cache_prediction_targets::target::WireRequest {
                    headers: &headers,
                    url: &url,
                },
                &usage,
                super::support::PLAIN_BODY,
            );
            collector.finalize(&mut log, &event).await;
            let observed = log.observation.expect("the request publishes");
            assert!(observed.observation.plan.is_none());
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("implicit_cache_without_breakpoints")
            );
        }
        Behavior::ForgedScopeIgnored => {
            let collector = collector(
                TestClock::at(100.0),
                router_with_baseline(),
                ScriptedCounter::fixed(5000),
            );
            let mut log = BaselineLog::default();
            let world = World::new();
            let route = route();
            let mut request = request(&route);
            request.route = None;
            collector
                .pre_call(&mut log, &request, &world.resolution())
                .await;
            assert!(log.context.is_none());
        }
        Behavior::InternalCallIgnored => {
            let collector = collector(
                TestClock::at(100.0),
                router_with_baseline(),
                ScriptedCounter::fixed(5000),
            );
            let mut log = BaselineLog::default();
            let world = World::new();
            let route = route();
            let mut request = request(&route);
            request.internal_call = true;
            collector
                .pre_call(&mut log, &request, &world.resolution())
                .await;
            assert!(log.context.is_none());
        }
        Behavior::SessionFallback => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            log.context = None;
            let world = World::new();
            let route = route();
            let request = PreCallRequest {
                route: Some(&route),
                call_type: CallType::AnthropicMessages,
                caller_hash: "caller-hash",
                metadata_session: Some("metadata-session"),
                session_id: None,
                call_session_id: None,
                internal_call: false,
                request_id: "req-1",
                started_at: 90.0,
            };
            collector
                .pre_call(&mut log, &request, &world.resolution())
                .await;
            let context = log
                .context
                .expect("the metadata session scopes the capture");
            assert_eq!(context.capture.session_id, "metadata-session");
        }
        Behavior::CountMemoScope => {
            let collector = collector(
                TestClock::at(100.0),
                Router::default(),
                ScriptedCounter::fixed(5000),
            );
            let target = target();
            let first = collector.count(&target, &json(r#"{"a": 1}"#)).await;
            let second = collector.count(&target, &json(r#"{"a": 1}"#)).await;
            assert_eq!(first, Some(5000));
            assert_eq!(second, Some(5000));
            assert_eq!(collector.counts_len(), 1);
            let other = collector.count(&target, &json(r#"{"a": 2}"#)).await;
            assert_eq!(other, Some(5000));
            assert_eq!(collector.counts_len(), 2);
        }
        Behavior::IncompleteStream => {
            let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
            let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
            let headers = headers();
            let usage = usage(CACHED_USAGE);
            let mut event = event(
                betterlite_anthropic::cache_prediction_targets::target::WireRequest {
                    headers: &headers,
                    url: &url,
                },
                &usage,
                TWO_PREFIXES,
            );
            event.stream = true;
            collector.finalize(&mut log, &event).await;
            let observed = log.observation.expect("the stream publishes");
            assert_eq!(observed.observation.outcome, Outcome::Uncertain);
            assert_eq!(
                observed.observation.reason.as_deref(),
                Some("incomplete_response")
            );
        }
        Behavior::DigestMatchesPythonJson => {
            assert_eq!(
                canonical_sha256(&json("null")),
                "74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b"
            );
            assert_eq!(
                canonical_sha256(&json(r#"{"b":1,"a":"é"}"#)),
                "6d9eb45284090145dc16661b06abe01185a16a7dabba07c992a131bffa6b8114"
            );
            assert_eq!(
                canonical_sha256(&json(r#"{"t":"a\"b\\c\nd"}"#)),
                "7d33c74e439e5eb7c7ef1ba28a3cff0e9cbc90bf2c74ebee38c585024a899417"
            );
            assert_eq!(
                canonical_sha256(&json(r#"["x",true,-2]"#)),
                "65253c5bbb168bd42a28df2bc44104a65ab670099909c2bfa95579f51c95bf02"
            );
            assert_eq!(
                canonical_sha256(&json(r#"" ""#)),
                "52109349dabf69106e04ec2f493fb8b6ade94ea100227cccce6559ab8b96553f"
            );
            assert_eq!(
                canonical_sha256(&json(r#""~""#)),
                "16eb8153916778ee5d314967029a338bc6e510c9972c48f1cffb93639389e7dd"
            );
            assert_eq!(
                canonical_sha256(&json(r#""\u0001""#)),
                "b81cfb0a6715e53b373345b49e8ad94eb55fd777519dc539373d0634973c186e"
            );
        }
        Behavior::ChatCompletionCallIgnored => {
            let collector = collector(
                TestClock::at(100.0),
                router_with_baseline(),
                ScriptedCounter::fixed(5000),
            );
            let world = World::new();
            let route = route();
            let mut request = request(&route);
            request.call_type = CallType::Completion;
            let mut fresh = BaselineLog::default();
            collector
                .pre_call(&mut fresh, &request, &world.resolution())
                .await;
            assert!(fresh.context.is_none());
            assert!(fresh.observation.is_none());
            let (_, mut existing) = attached(ScriptedCounter::fixed(5000)).await;
            assert!(existing.context.is_some());
            collector
                .pre_call(&mut existing, &request, &world.resolution())
                .await;
            assert!(existing.context.is_some());
            assert!(existing.observation.is_none());
            assert!(
                existing
                    .context
                    .as_ref()
                    .is_some_and(|context| context.invalidated.is_none())
            );
        }
        Behavior::ScopeSeparatesInputs => {
            let base_router = router_with_baseline();
            let base_route = route();
            let first = captured_scope(
                base_router.clone(),
                &base_route,
                "caller-hash",
                "baseline-session",
            )
            .await;
            let repeated = captured_scope(
                base_router.clone(),
                &base_route,
                "caller-hash",
                "baseline-session",
            )
            .await;
            assert_eq!(first, repeated);
            let caller_scope = captured_scope(
                base_router.clone(),
                &base_route,
                "other-caller",
                "baseline-session",
            )
            .await;
            assert_ne!(caller_scope, first);
            let session_scope = captured_scope(
                base_router.clone(),
                &base_route,
                "caller-hash",
                "other-session",
            )
            .await;
            assert_ne!(session_scope, first);
            let mut router_route = base_route.clone();
            router_route.router_name = "other-router".to_owned();
            let router_scope = captured_scope(
                base_router.clone(),
                &router_route,
                "caller-hash",
                "baseline-session",
            )
            .await;
            assert_ne!(router_scope, first);
            let mut deployment_route = base_route.clone();
            deployment_route.baseline_deployment_id = "other-baseline".to_owned();
            let mut deployment_router = base_router.clone();
            if let Some(deployment_entry) = deployment_router.deployments.first_mut() {
                deployment_entry
                    .model_info
                    .insert("id".to_owned(), json(r#""other-baseline""#));
            }
            if let Some(moved_prices) = deployment_router.prices.remove("baseline") {
                deployment_router
                    .prices
                    .insert("other-baseline".to_owned(), moved_prices);
            }
            let deployment_scope = captured_scope(
                deployment_router,
                &deployment_route,
                "caller-hash",
                "baseline-session",
            )
            .await;
            assert_ne!(deployment_scope, first);
            let mut params_router = base_router.clone();
            if let Some(params_entry) = params_router.deployments.first_mut() {
                params_entry
                    .litellm_params
                    .insert("rpm".to_owned(), json("10"));
            }
            let params_scope = captured_scope(
                params_router,
                &base_route,
                "caller-hash",
                "baseline-session",
            )
            .await;
            assert_ne!(params_scope, first);
            let mut prices_router = base_router;
            if let Some(entry) = prices_router.prices.get_mut("baseline") {
                entry.insert("input_cost_per_token".to_owned(), json("0.001"));
            }
            let prices_scope = captured_scope(
                prices_router,
                &base_route,
                "caller-hash",
                "baseline-session",
            )
            .await;
            assert_ne!(prices_scope, first);
        }
    }
}

fn baseline(model: &str, deployment_id: Option<&str>) -> Baseline {
    Baseline {
        model: model.to_owned(),
        deployment_id: deployment_id.map(str::to_owned),
    }
}

fn parent() -> Vec<DeploymentSpec> {
    vec![
        spec(
            "cheap",
            r#"{"model": "anthropic/claude-haiku-4-5"}"#,
            r#"{"id": "cheap-id"}"#,
        ),
        spec(
            "top",
            r#"{"model": "anthropic/claude-opus-5"}"#,
            r#"{"id": "top-id"}"#,
        ),
        spec(
            "pool",
            r#"{"model": "anthropic/claude-haiku-4-5"}"#,
            r#"{"id": "pool-a"}"#,
        ),
        spec(
            "pool",
            r#"{"model": "anthropic/claude-opus-5"}"#,
            r#"{"id": "pool-b"}"#,
        ),
    ]
}

fn tier_set(definitions: Option<Vec<TierDefinition>>, pools: &[(&str, Vec<&str>)]) -> TierSet {
    let mut built = std::collections::BTreeMap::new();
    for (tier, entries) in pools {
        let models: Vec<TierModelEntry> = entries
            .iter()
            .map(|name| TierModelEntry {
                model_name: (*name).to_owned(),
                params: IndexMap::new(),
            })
            .collect();
        built.insert((*tier).to_owned(), TierPool::Pool(models));
    }
    TierSet {
        definitions,
        pools: built,
        labels: std::collections::BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

fn target() -> betterlite_anthropic::cache_prediction_targets::target::NativePredictionTarget {
    betterlite_anthropic::cache_prediction_targets::target::NativePredictionTarget {
        model: "claude-opus-5".to_owned(),
        api_key: secrecy::SecretString::from("test-selected"),
        api_base: "https://api.anthropic.com".to_owned(),
    }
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

async fn finished(counter: ScriptedCounter) -> BaselineLog {
    let (collector, mut log) = attached(counter).await;
    let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
    let headers = headers();
    let usage = usage(CACHED_USAGE);
    let event = event(
        betterlite_anthropic::cache_prediction_targets::target::WireRequest {
            headers: &headers,
            url: &url,
        },
        &usage,
        BODY,
    );
    collector.finalize(&mut log, &event).await;
    log
}

async fn captured_scope(
    router: Router,
    route: &RouteStamp,
    caller_hash: &str,
    session: &str,
) -> String {
    let collector = collector(TestClock::at(100.0), router, ScriptedCounter::fixed(5000));
    let mut log = BaselineLog::default();
    let world = World::new();
    let mut request = request(route);
    request.caller_hash = caller_hash;
    request.session_id = Some(session);
    collector
        .pre_call(&mut log, &request, &world.resolution())
        .await;
    log.context.expect("the capture attaches").capture.scope
}
