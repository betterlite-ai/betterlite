use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::routing_groups::RoutingGroupsSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::RoutingStrategy;
use betterlite_models::decisions::Json;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::tag_routing::service::TagPolicy;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{FallbackRuns as _, Routing as _};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterChains, RouterError, Selection,
};
use serde_json::Number;

use super::support::{
    Absent, Cooling, Services, chat_request, cooled_walk, entry, lock, parts, server_error, text,
    two_deployments,
};
use crate::completion_ports::errors::object;
use crate::completion_ports::fallbacks::FallbacksAdapter;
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

fn bare_run() -> FallbackRun {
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
