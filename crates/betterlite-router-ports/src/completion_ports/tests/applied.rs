use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_config::sections::routing_groups::RoutingGroupsSettings;
use betterlite_config::sections::routing_timeouts::Raw as RawTimeouts;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::RoutingStrategy;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::{BudgetExceededDetails, GuardrailDetails};
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::services::{CoolingDeploymentsFuture, RouteServices};
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_timeouts::global::GlobalRequestTimeout;
use betterlite_router::routing_timeouts::plan::{RouterTimeoutSources, resolve_router_timeouts};
use betterlite_router::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use betterlite_router::static_eligibility::error::EligibilityError;
use betterlite_router::static_eligibility::rpm::RateLimited;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as DispatchStrategy;
use betterlite_router::tag_routing::service::TagPolicy;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::ports::{FallbackRuns as _, Routing as _};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterChains, RouterError, Selection,
};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

use super::support::{
    Absent, Cooling, Services, Target, chat_request, completion, cooled_walk, entry, lock, parts,
    server_error, text, two_deployments, with_backup,
};
use crate::completion_ports::error_classes::selection_error;
use crate::completion_ports::errors::object;
use crate::completion_ports::fallbacks::FallbacksAdapter;
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::completion_ports::routing::RoutingAdapter;
use crate::proxy_router::router::ProxyRouter;

// what update_settings would publish for these pairs, swapped into the router the way the database sync does
pub(crate) fn install_applied(router: &ProxyRouter, entries: &[(&str, &str)]) {
    let values: BTreeMap<String, JsonValue> = entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), serde_json::from_str(value).unwrap()))
        .collect();
    let applied = AppliedSettings::from_values(&values).unwrap();
    *router.applied.write().unwrap() = Arc::new(applied);
}

#[derive(Default)]
struct AlwaysDown {
    seen: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl AsyncAttempt for AlwaysDown {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        lock(&self.seen).push(request);
        Err(RouterError::from(server_error()))
    }
}

pub(super) fn bare_run() -> FallbackRun {
    FallbackRun {
        request: chat_request("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    }
}

async fn attempts_with(entries: &[(&str, &str)]) -> usize {
    let router = two_deployments();
    install_applied(&router, entries);
    let attempt = Arc::new(AlwaysDown::default());
    let handed: Arc<dyn AsyncAttempt> = Arc::<AlwaysDown>::clone(&attempt);
    let answer = cooled_walk(router, Arc::new(Services))
        .run(Box::new(bare_run()), handed)
        .await;
    assert!(answer.is_err());
    lock(&attempt.seen).len()
}

#[tokio::test]
async fn applied_num_retries_replace_the_constructor_value() {
    assert_eq!(attempts_with(&[]).await, 2);
    assert_eq!(attempts_with(&[("num_retries", "3")]).await, 4);
    assert_eq!(attempts_with(&[("num_retries", "0")]).await, 1);
}

#[tokio::test]
async fn applied_num_retries_lose_to_the_request_value() {
    let router = two_deployments();
    install_applied(&router, &[("num_retries", "3")]);
    let attempt = Arc::new(AlwaysDown::default());
    let handed: Arc<dyn AsyncAttempt> = Arc::<AlwaysDown>::clone(&attempt);
    let mut run = bare_run();
    run.request.insert(
        String::from("num_retries"),
        Json::Number(Number::from(0_i64)),
    );
    let answer = cooled_walk(router, Arc::new(Services))
        .run(Box::new(run), handed)
        .await;
    assert!(answer.is_err());
    assert_eq!(lock(&attempt.seen).len(), 1);
}

#[test]
fn applied_router_chains_answer_the_applied_chains() {
    let router = two_deployments();
    let walk = cooled_walk(Arc::clone(&router), Arc::new(Services));
    assert_eq!(walk.router_chains(), RouterChains::default());
    install_applied(
        &router,
        &[
            ("fallbacks", r#"[{"chat":["backup"]}]"#),
            ("context_window_fallbacks", "null"),
        ],
    );
    let chains = walk.router_chains();
    let expected: Json = serde_json::from_str(r#"[{"chat":["backup"]}]"#).unwrap();
    assert_eq!(chains.fallbacks, Some(expected));
    assert_eq!(chains.context_window_fallbacks, Some(Json::Null));
}

#[test]
fn applied_router_chains_are_empty_without_a_router() {
    let walk = FallbacksAdapter {
        source: Arc::new(Absent),
        config: cooled_walk(two_deployments(), Arc::new(Services)).config,
    };
    assert_eq!(walk.router_chains(), RouterChains::default());
}

#[rstest]
#[case::ordinary(false, &[], "12.0")]
#[case::streaming(true, &[], "20.0")]
#[case::updated(false, &[("timeout", "17")], "17.0")]
#[case::updated_streaming(true, &[("timeout", "17")], "20.0")]
#[tokio::test]
async fn applied_completion_timeouts_reach_both_targets(
    #[case] stream: bool,
    #[case] applied: &[(&str, &str)],
    #[case] expected: &str,
) {
    let mut router = two_deployments();
    let walk = configured_walk(
        &mut router,
        r#"{"router_settings":{"timeout":12,"stream_timeout":20}}"#,
    );
    let target = Arc::new(Target::default());
    let mut gateway = completion(
        Arc::clone(&router),
        Arc::clone(&target),
        Arc::new(walk),
        Arc::new(UnmanagedPrompts),
    );
    Arc::get_mut(&mut gateway.settings)
        .unwrap()
        .default_litellm_params =
        serde_json::from_str(r#"{"timeout":30,"stream_timeout":10}"#).unwrap();
    install_applied(&router, applied);
    let mut request = chat_request("chat");
    request.insert(String::from("stream"), Json::Bool(stream));
    gateway
        .completion(request.clone(), None, None)
        .await
        .unwrap();
    gateway.acompletion(request, None, None).await.unwrap();
    let value: Json = serde_json::from_str(expected).unwrap();
    let calls = lock(&target.seen);
    let [sync, asynchronous] = calls.as_slice() else {
        panic!("expected both completion targets");
    };
    assert_eq!(sync.get("timeout"), Some(&value));
    assert_eq!(asynchronous.get("timeout"), Some(&value));
}

#[test]
fn completion_timeouts_keep_startup_values_without_a_router() {
    let mut router = two_deployments();
    let mut walk = configured_walk(
        &mut router,
        r#"{"router_settings":{"timeout":600},"litellm_settings":{"request_timeout":4}}"#,
    );
    walk.source = Arc::new(Absent);
    let effective = walk.router_timeouts();
    assert_eq!(effective.timeout.to_bits(), 600.0_f64.to_bits());
    assert!(effective.explicit_timeout);
    assert_eq!(
        effective.request_timeout.unwrap().to_bits(),
        4.0_f64.to_bits()
    );
    assert!(effective.stream_timeout.is_none());
}

fn configured_walk(router: &mut Arc<ProxyRouter>, config: &str) -> FallbacksAdapter {
    let raw: RawTimeouts = serde_json::from_str(config).unwrap();
    let settings = raw.convert(&BTreeMap::<String, String>::new()).unwrap();
    let sources = RouterTimeoutSources {
        timeout: settings.router.timeout.map(TimeoutSeconds),
        stream_timeout: settings.router.stream_timeout.map(TimeoutSeconds),
        default_stream_timeout: settings.router.default_stream_timeout.map(TimeoutSeconds),
    };
    let global = GlobalRequestTimeout {
        seconds: TimeoutSeconds(settings.global.seconds),
        explicitly_set: settings.global.explicitly_set,
    };
    Arc::get_mut(router).unwrap().settings.timeout = settings.router.timeout;
    let mut walk = cooled_walk(Arc::clone(router), Arc::new(Services));
    Arc::get_mut(&mut walk.config).unwrap().timeouts = resolve_router_timeouts(&sources, global);
    walk
}

#[rstest]
#[case::implicit("{}", &[], false)]
#[case::startup(r#"{"router_settings":{"timeout":6000}}"#, &[], true)]
#[case::runtime("{}", &[("timeout", "6000")], true)]
#[case::global(r#"{"litellm_settings":{"request_timeout":6000}}"#, &[], true)]
#[tokio::test]
async fn only_implicit_package_timeout_is_omitted(
    #[case] config: &str,
    #[case] applied: &[(&str, &str)],
    #[case] expected: bool,
) {
    let mut router = two_deployments();
    let walk = configured_walk(&mut router, config);
    install_applied(&router, applied);
    let effective = walk.router_timeouts();
    let target = Arc::new(Target::default());
    let gateway = completion(
        router,
        Arc::clone(&target),
        Arc::new(walk),
        Arc::new(UnmanagedPrompts),
    );
    assert!(gateway.settings.default_litellm_params.is_empty());
    let request = chat_request("chat");
    gateway
        .completion(request.clone(), None, None)
        .await
        .unwrap();
    gateway.acompletion(request, None, None).await.unwrap();
    let value = expected.then(|| Json::Number(Number::from_f64(6000.0_f64).unwrap()));
    let calls = lock(&target.seen);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].get("timeout"), value.as_ref());
    assert_eq!(calls[1].get("timeout"), value.as_ref());
    assert_eq!(effective.explicit_timeout, expected);
    assert!(effective.request_timeout.is_none());
}

#[tokio::test]
async fn applied_flags_route_only_the_matching_prefixed_tag() {
    assert!(Services.tag_policy().is_none());
    let mut east = entry("chat", "dep-a", "openai/gpt-4o");
    east.litellm_params
        .insert(String::from("tags"), Json::List(vec![text("east")]));
    let mut west = entry("chat", "dep-b", "openai/gpt-4o-mini");
    west.litellm_params
        .insert(String::from("tags"), Json::List(vec![text("west")]));
    let router = Arc::new(ProxyRouter::build(parts(vec![east, west])).unwrap());
    let routing = super::adapter(Arc::clone(&router));
    let mut request = chat_request("chat");
    request.insert(
        String::from("metadata"),
        serde_json::from_str(r#"{"tags":["route:east"]}"#).unwrap(),
    );
    let messages = request.get("messages").unwrap();
    let selection = Selection("chat", messages, None, &request, None, None);
    routing.select(&selection).await.unwrap();
    install_applied(&router, &[("enable_tag_filtering", "true")]);
    routing.select(&selection).await.unwrap_err();
    install_applied(
        &router,
        &[
            ("enable_tag_filtering", "true"),
            ("tag_routing_prefix", r#""route:""#),
        ],
    );
    let chosen = routing.select(&selection).await.unwrap();
    assert_eq!(chosen.model_info.get("id"), Some(&text("dep-a")));
    install_applied(&router, &[("enable_tag_filtering", "false")]);
    routing.select(&selection).await.unwrap();
}

// A provider failure stamped with the deployment id, followed by a real selection on the retry.
struct FailedPrimary {
    routing: RoutingAdapter,
    calls: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl AsyncAttempt for FailedPrimary {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        lock(&self.calls).push(request.clone());
        if !request.contains_key("_excluded_deployment_ids") {
            let mut error = RouterError::from(server_error());
            error.failed_deployment_id = Some(String::from("dep-a"));
            return Err(error);
        }
        let messages = request.get("messages").unwrap();
        let selection = Selection("chat", messages, None, &request, None, None);
        let picked = self.routing.select(&selection).await?;
        assert_eq!(picked.model_info.get("id"), Some(&text("dep-b")));
        Ok(AsyncAnswer::Response(Box::new(text("ok"))))
    }
}

async fn weighted_attempts(walk: &FallbacksAdapter, run: FallbackRun) -> Vec<RequestMap> {
    let attempt = Arc::new(FailedPrimary {
        routing: super::adapter(walk.source.current().unwrap()),
        calls: Mutex::default(),
    });
    let handed: Arc<dyn AsyncAttempt> = Arc::<FailedPrimary>::clone(&attempt);
    let response = walk.run(Box::new(run), handed).await;
    let calls = lock(&attempt.calls).clone();
    assert_eq!(response.is_ok(), calls.len() == 2);
    calls
}

#[tokio::test]
async fn applied_flags_weighted_failover_excludes_the_failed_deployment() {
    let router = two_deployments();
    let walk = cooled_walk(Arc::clone(&router), Arc::new(Services));
    install_applied(&router, &[("num_retries", "0")]);
    assert_eq!(weighted_attempts(&walk, bare_run()).await.len(), 1);
    install_applied(
        &router,
        &[("num_retries", "0"), ("enable_weighted_failover", "true")],
    );
    let calls = weighted_attempts(&walk, bare_run()).await;
    assert_eq!(calls.len(), 2);
    let retry = calls.last().unwrap();
    let excluded = Json::List(vec![text("dep-a")]);
    assert_eq!(retry.get("model"), Some(&text("chat")));
    assert_eq!(retry.get("_excluded_deployment_ids"), Some(&excluded));
    let metadata = object(retry, "metadata");
    assert_eq!(metadata.get("_failover_excluded_ids"), Some(&excluded));
    assert_eq!(
        metadata.get("attempted_fallbacks"),
        Some(&Json::Number(Number::from(1_i64)))
    );
    let cooled = cooled_walk(router, Arc::new(Cooling(Vec::new())));
    assert_eq!(weighted_attempts(&cooled, bare_run()).await.len(), 1);
}

struct WeightedStartup;

impl RouteServices for WeightedStartup {
    fn weighted_failover(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn applied_flags_weighted_startup_and_prior_exclusions() {
    let router = two_deployments();
    let walk = cooled_walk(Arc::clone(&router), Arc::new(WeightedStartup));
    install_applied(&router, &[("num_retries", "0")]);
    let mut run = bare_run();
    run.request.insert(
        String::from("litellm_metadata"),
        serde_json::from_str(r#"{"_failover_excluded_ids":["earlier"]}"#).unwrap(),
    );
    let calls = weighted_attempts(&walk, run).await;
    assert_eq!(calls.len(), 2);
    let retry = calls.last().unwrap();
    let excluded = Json::List(vec![text("earlier"), text("dep-a")]);
    assert_eq!(retry.get("_excluded_deployment_ids"), Some(&excluded));
    let metadata = object(retry, "litellm_metadata");
    assert_eq!(metadata.get("_failover_excluded_ids"), Some(&excluded));
    let mut exhausted = bare_run();
    exhausted.request.insert(
        String::from("litellm_metadata"),
        serde_json::from_str(r#"{"_failover_excluded_ids":["dep-b"]}"#).unwrap(),
    );
    assert_eq!(weighted_attempts(&walk, exhausted).await.len(), 1);
    install_applied(
        &router,
        &[("num_retries", "0"), ("enable_weighted_failover", "false")],
    );
    assert_eq!(weighted_attempts(&walk, bare_run()).await.len(), 1);
}

#[tokio::test]
async fn applied_flags_weighted_requires_simple_shuffle_for_the_group() {
    let entries = vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
    ];
    let mut base = parts(entries.clone());
    base.settings.routing_strategy = Some(RoutingStrategy::LeastBusy);
    let global = Arc::new(ProxyRouter::build(base).unwrap());
    install_applied(&global, &[("num_retries", "0")]);
    let walk = cooled_walk(global, Arc::new(WeightedStartup));
    assert_eq!(weighted_attempts(&walk, bare_run()).await.len(), 1);
    let mut settings = parts(entries);
    settings.settings.routing_strategy = Some(RoutingStrategy::LeastBusy);
    settings.routing_groups = Some(Box::new(RoutingGroupsSettings {
        groups: vec![super::routes::group("team", &["chat"], "simple-shuffle")],
    }));
    let grouped = Arc::new(ProxyRouter::build(settings).unwrap());
    install_applied(&grouped, &[("num_retries", "0")]);
    let grouped_walk = cooled_walk(grouped, Arc::new(WeightedStartup));
    assert_eq!(weighted_attempts(&grouped_walk, bare_run()).await.len(), 2);
}

#[tokio::test]
async fn applied_flags_selection_honors_all_excluded_ids() {
    let routing = super::adapter(two_deployments());
    let mut request = chat_request("chat");
    request.insert(
        String::from("_excluded_deployment_ids"),
        Json::List(vec![text("dep-b"), text("dep-a")]),
    );
    let selection = Selection(
        "chat",
        request.get("messages").unwrap(),
        None,
        &request,
        None,
        None,
    );
    routing.select(&selection).await.unwrap_err();
}

struct TaggedStartup(TagPolicy);

impl RouteServices for TaggedStartup {
    fn tag_policy(&self) -> Option<&TagPolicy> {
        Some(&self.0)
    }
}

#[tokio::test]
async fn applied_flags_tag_override_preserves_the_startup_match_mode() {
    let mut east = entry("chat", "dep-a", "openai/gpt-4o");
    east.litellm_params
        .insert(String::from("tags"), Json::List(vec![text("east")]));
    let router = Arc::new(ProxyRouter::build(parts(vec![east])).unwrap());
    let mut routing = super::adapter(Arc::clone(&router));
    let policy = TagPolicy {
        enable_tag_filtering: Some(true),
        match_any: false,
        routing_prefix: String::from("zone:"),
    };
    Arc::get_mut(&mut routing.config).unwrap().services = Arc::new(TaggedStartup(policy));
    let mut request = chat_request("chat");
    request.insert(
        String::from("litellm_metadata"),
        serde_json::from_str(r#"{"tags":["zone:east"]}"#).unwrap(),
    );
    let messages = request.get("messages").unwrap().clone();
    let selection = Selection("chat", &messages, None, &request, None, None);
    routing.select(&selection).await.unwrap();
    install_applied(&router, &[("tag_routing_prefix", r#""""#)]);
    routing.select(&selection).await.unwrap_err();
    install_applied(&router, &[("enable_tag_filtering", "false")]);
    request.insert(
        String::from("litellm_metadata"),
        serde_json::from_str(r#"{"tags":["zone:east","zone:west"]}"#).unwrap(),
    );
    let disabled = Selection("chat", &messages, None, &request, None, None);
    routing.select(&disabled).await.unwrap();
    request.insert(String::from("enable_tag_filtering"), Json::Bool(true));
    let forced = Selection("chat", &messages, None, &request, None, None);
    routing.select(&forced).await.unwrap_err();
}

#[test]
fn indexes_fallback_metadata_follows_alias_removal() {
    let router = super::aliased_router();
    let walk = cooled_walk(Arc::clone(&router), Arc::new(Services));
    let mut request = chat_request("smart");
    walk.update("smart", &mut request).unwrap();
    let before = object(&request, "metadata");
    assert_eq!(before.get("model_group_alias"), Some(&text("smart")));
    *router.indexes.write().unwrap() = two_deployments().indexes_snapshot();
    walk.update("smart", &mut request).unwrap();
    let after = object(&request, "metadata");
    assert_eq!(after.get("model_group_alias"), Some(&Json::Null));
}

struct CoolingWest;

impl RouteServices for CoolingWest {
    fn cooling_deployments<'read>(
        &'read self,
        _ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        Box::pin(ready(vec![String::from("dep-west")]))
    }
}

#[rstest]
#[case::group_requires_filtering(true, "false", "east")]
#[case::group_disables_filtering(false, "true", "east")]
#[case::cooled_tag_is_known(true, "true", "default")]
#[tokio::test]
async fn applied_flags_cooling_deployment_keeps_group_override(
    #[case] enabled: bool,
    #[case] global: &str,
    #[case] healthy_tag: &str,
) {
    let mut east = entry("chat", "dep-east", "openai/gpt-4o");
    east.litellm_params
        .insert(String::from("tags"), Json::List(vec![text(healthy_tag)]));
    let mut west = entry("chat", "dep-west", "openai/gpt-4o-mini");
    west.litellm_params
        .insert(String::from("tags"), Json::List(vec![text("west")]));
    west.model_info
        .insert(String::from("enable_tag_filtering"), Json::Bool(enabled));
    let router = Arc::new(ProxyRouter::build(parts(vec![east, west])).unwrap());
    let mut routing = super::adapter(Arc::clone(&router));
    Arc::get_mut(&mut routing.config).unwrap().services = Arc::new(CoolingWest);
    install_applied(&router, &[("enable_tag_filtering", global)]);
    let mut request = chat_request("chat");
    request.insert(
        String::from("metadata"),
        serde_json::from_str(r#"{"tags":["west"]}"#).unwrap(),
    );
    let messages = request.get("messages").unwrap();
    let selection = Selection("chat", messages, None, &request, None, None);
    let result = routing.select(&selection).await;
    if enabled {
        result.unwrap_err();
    } else {
        assert_eq!(
            result.unwrap().model_info.get("id"),
            Some(&text("dep-east"))
        );
    }
}

fn filtering_member() -> ModelEntry {
    let mut member = entry("chat", "dep-east", "openai/gpt-4o");
    member
        .litellm_params
        .insert(String::from("tags"), Json::List(vec![text("east")]));
    member
        .model_info
        .insert(String::from("enable_tag_filtering"), Json::Bool(true));
    member
}

#[tokio::test]
async fn applied_flags_callable_group_uses_its_own_tag_policy() {
    let mut settings = parts(vec![filtering_member()]);
    settings.routing_groups = Some(Box::new(RoutingGroupsSettings {
        groups: vec![super::routes::group("team", &["chat"], "simple-shuffle")],
    }));
    let router = Arc::new(ProxyRouter::build(settings).unwrap());
    let routing = super::adapter(Arc::clone(&router));
    install_applied(&router, &[("enable_tag_filtering", "false")]);
    let mut request = chat_request("team");
    request.insert(
        String::from("metadata"),
        serde_json::from_str(r#"{"tags":["west"]}"#).unwrap(),
    );
    let messages = request.get("messages").unwrap();
    let team = Selection("team", messages, None, &request, None, None);
    let picked = routing.select(&team).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-east")));
    install_applied(&router, &[("enable_tag_filtering", "true")]);
    let error = routing.select(&team).await.unwrap_err();
    assert!(error.to_string().contains("model=team and tags=['west']"));
}

#[rstest]
#[case::alias("short")]
#[case::default_fallback("missing")]
#[tokio::test]
async fn applied_flags_tag_policy_uses_the_resolved_name(#[case] model: &str) {
    let mut settings = parts(vec![filtering_member()]);
    settings.model_group_alias.insert(
        String::from("short"),
        GroupAlias {
            model: String::from("chat"),
            hidden: false,
        },
    );
    settings.settings.fallbacks = vec![BTreeMap::from([(
        String::from("*"),
        vec![FallbackTarget::Model(String::from("chat"))],
    )])];
    let router = Arc::new(ProxyRouter::build(settings).unwrap());
    let routing = super::adapter(Arc::clone(&router));
    install_applied(&router, &[("enable_tag_filtering", "false")]);
    let mut request = chat_request(model);
    request.insert(
        String::from("metadata"),
        serde_json::from_str(r#"{"tags":["east","west"],"_consumed_request_tags":{"model_group":"chat","tags":["east"]}}"#).unwrap(),
    );
    let messages = request.get("messages").unwrap();
    let selection = Selection(model, messages, None, &request, None, None);
    let error = routing.select(&selection).await.unwrap_err();
    assert!(error.to_string().contains("model=chat and tags=['west']"));
}

fn east_only(strategy: DispatchStrategy) -> (Arc<ProxyRouter>, RoutingAdapter) {
    let mut east = entry("chat", "dep-east", "openai/gpt-4o");
    east.litellm_params
        .insert(String::from("tags"), Json::List(vec![text("east")]));
    let router = Arc::new(ProxyRouter::build(parts(vec![east])).unwrap());
    let mut routing = super::adapter(Arc::clone(&router));
    Arc::get_mut(&mut routing.config).unwrap().strategy = strategy;
    (router, routing)
}

fn west_tagged_request() -> RequestMap {
    let mut request = chat_request("chat");
    request.insert(
        String::from("metadata"),
        serde_json::from_str(r#"{"tags":["west"]}"#).unwrap(),
    );
    request
}

#[rstest]
#[case::shuffle(DispatchStrategy::SimpleShuffle, true)]
#[case::legacy_usage(DispatchStrategy::UsageBasedRouting, false)]
#[tokio::test]
async fn applied_flags_blocking_selection_skips_live_tag_filter(
    #[case] strategy: DispatchStrategy,
    #[case] async_filter: bool,
) {
    let (router, routing) = east_only(strategy);
    let request = west_tagged_request();
    let messages = request.get("messages").unwrap();
    let selection = Selection("chat", messages, None, &request, None, None);
    install_applied(&router, &[("enable_tag_filtering", "true")]);
    let selected = routing.select(&selection).await;
    if async_filter {
        let error = selected.unwrap_err();
        assert!(error.to_string().contains("model=chat and tags=['west']"));
    } else {
        assert_eq!(
            selected.unwrap().model_info.get("id"),
            Some(&text("dep-east"))
        );
    }
    let picked = routing.select_sync(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-east")));
}

#[tokio::test]
async fn applied_flags_lar1_async_selection_uses_live_tag_filter() {
    let (router, routing) = east_only(DispatchStrategy::Lar1);
    let request = west_tagged_request();
    let messages = request.get("messages").unwrap();
    let selection = Selection("chat", messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-east")));
    install_applied(&router, &[("enable_tag_filtering", "true")]);
    let error = routing.select(&selection).await.unwrap_err();
    assert!(error.to_string().contains("model=chat and tags=['west']"));
}

#[tokio::test]
async fn applied_flags_weighted_failure_resumes_backup_at_original_depth() {
    let router = with_backup();
    install_applied(
        &router,
        &[("num_retries", "0"), ("enable_weighted_failover", "true")],
    );
    let target = Arc::new(Target::default());
    let body = serde_json::from_str(r#"{"choices":[{"index":0,"finish_reason":"stop"}]}"#).unwrap();
    lock(&target.answers).extend([
        Err(CallError::from(server_error())),
        Err(CallError::from(server_error())),
        Ok(CallOutcome::Response(body)),
    ]);
    let walk = Arc::new(cooled_walk(Arc::clone(&router), Arc::new(Services)));
    let gateway = completion(
        router,
        Arc::clone(&target),
        walk,
        Arc::new(UnmanagedPrompts),
    );
    let mut request = chat_request("chat");
    request.insert(
        String::from("max_fallbacks"),
        Json::Number(Number::from(1_i64)),
    );
    request.insert(
        String::from("fallbacks"),
        serde_json::from_str(r#"[{"chat":["backup"]}]"#).unwrap(),
    );
    gateway.acompletion(request, None, None).await.unwrap();
    let calls = lock(&target.seen).clone();
    let [first, retry, backup] = calls.as_slice() else {
        panic!("expected two chat deployments followed by the backup");
    };
    assert_ne!(first.get("model"), retry.get("model"));
    assert!(!retry.contains_key("_excluded_deployment_ids"));
    assert_eq!(backup.get("model"), Some(&text("openai/gpt-4.1")));
    assert!(!backup.contains_key("_excluded_deployment_ids"));
}

// Return the second failure from the same group, then observe what the backup receives.
struct RetryFailure(RouterError);

#[async_trait]
impl AsyncAttempt for RetryFailure {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        if request.get("model") == Some(&text("backup")) {
            assert_eq!(
                request.get("fallback_depth"),
                Some(&Json::Number(Number::from(1_i64)))
            );
            let Some(Json::List(attempted)) = request.get(ATTEMPTED_TARGETS) else {
                panic!("the backup should know both previous attempts");
            };
            assert!(attempted.contains(&text("chat")));
            assert_eq!(attempted.len(), 2);
            return Ok(AsyncAnswer::Response(Box::new(text("backup"))));
        }
        if request.contains_key("_excluded_deployment_ids") {
            return Err(self.0.clone());
        }
        let mut original = RouterError::from(server_error());
        original.failed_deployment_id = Some(String::from("dep-a"));
        Err(original)
    }
}

async fn failed_retry(error: RouterError, chain: &str) -> Result<AsyncAnswer, RouterError> {
    let router = with_backup();
    install_applied(
        &router,
        &[("num_retries", "0"), ("enable_weighted_failover", "true")],
    );
    let mut run = bare_run();
    // A re-entered hop carries the set the weighted walk and the backup must share.
    run.request
        .insert(String::from(ATTEMPTED_TARGETS), Json::List(Vec::new()));
    run.request.insert(
        String::from("max_fallbacks"),
        Json::Number(Number::from(1_i64)),
    );
    run.fallbacks = serde_json::from_str(chain).unwrap();
    cooled_walk(router, Arc::new(Services))
        .run(Box::new(run), Arc::new(RetryFailure(error)))
        .await
}

#[tokio::test]
async fn applied_flags_retry_preserves_original_failure_without_backup() {
    let mut second = RouterError::from(server_error());
    second.failed_deployment_id = Some(String::from("dep-b"));
    let Err(error) = failed_retry(second, "null").await else {
        panic!("neither deployment answers");
    };
    assert_eq!(error.failed_deployment_id.as_deref(), Some("dep-a"));
}

#[tokio::test]
async fn applied_flags_retry_propagates_unexpected_errors() {
    let mut second = RouterError::from("invalid internal argument");
    second.timeout = Some(Box::new(text("retry timeout")));
    let Err(error) = failed_retry(second, r#"[{"chat":["backup"]}]"#).await else {
        panic!("unexpected failure should leave the walk");
    };
    assert_eq!(error.to_string(), "invalid internal argument");
    assert_eq!(error.timeout.as_deref(), Some(&text("retry timeout")));
}

#[rstest]
#[case::all_cooling(&["dep-a", "dep-b"])]
#[case::rate_limit(&[])]
#[tokio::test]
async fn applied_flags_retry_exhaustion_preserves_attempts_for_backup(#[case] cooling: &[&str]) {
    let mut config = super::routes::plain_config();
    config.services = Arc::new(Cooling(cooling.iter().map(|id| (*id).to_owned()).collect()));
    let error = super::routes::pick(two_deployments(), config, "chat")
        .await
        .unwrap_err();
    let answer = failed_retry(error, r#"[{"chat":["backup"]}]"#)
        .await
        .unwrap();
    let AsyncAnswer::Response(body) = answer else {
        panic!("the backup returns a body");
    };
    assert_eq!(*body, text("backup"));
}

#[tokio::test]
async fn applied_flags_basic_rate_limit_resumes_client_fallbacks() {
    let limited = RateLimited {
        model: String::from("chat"),
    };
    let error = selection_error(
        RoutingError::Eligibility(EligibilityError::RateLimited(limited)),
        Some("chat"),
    );
    let answer = failed_retry(error, r#"["backup"]"#).await.unwrap();
    let AsyncAnswer::Response(body) = answer else {
        panic!("the client backup returns a body");
    };
    assert_eq!(*body, text("backup"));
}

pub(super) fn budget_exceeded() -> ErrorClass {
    ErrorClass::BudgetExceeded(Box::new(BudgetExceededDetails {
        current_cost: Decimal::ONE,
        max_budget: Decimal::ZERO,
        message: None,
        provider: String::new(),
        entity_type: None,
        entity_id: None,
        status_code: 422,
    }))
}

#[rstest]
#[case::guardrail(ErrorClass::GuardrailRaised(Box::new(GuardrailDetails {
    guardrail_name: None,
    message: String::from("blocked"),
    status_code: 400,
    blocked_content: true,
})))]
#[case::budget(budget_exceeded())]
#[tokio::test]
async fn applied_flags_retry_respects_non_provider_failures(#[case] class: ErrorClass) {
    let second = RouterError::from(class.clone());
    let Err(error) = failed_retry(second, r#"[{"chat":["backup"]}]"#).await else {
        panic!("a budget or guardrail stopped the request");
    };
    assert_eq!(error.class, class);
}
