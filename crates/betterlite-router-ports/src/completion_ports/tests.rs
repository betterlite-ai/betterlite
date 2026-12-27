#![cfg(test)]
pub(crate) mod applied;
mod cache;
mod callers;
mod compaction_calls;
mod compaction_messages;
mod eligibility;
mod encrypted_affinity;
mod errors;
mod flows;
mod no_deployment_mapping;
mod observations;
mod retry_after_reads;
mod router_compaction_behaviors;
mod routes;
pub(crate) mod support;
mod walks;
use self::support::{
    Absent, COOLDOWN, Cooldowns, OverLimit, Services, Unknown, Unlimited, chat_request, entry,
    fallbacks_adapter, lock, parts, routing_config, server_error, text, two_deployments,
    with_backup,
};
use super::errors::{RETRY_SKIPPED, sdk_deployment};
use super::routing::RoutingAdapter;
use super::routing::route_inputs::typed_messages;
use super::routing_helpers::{RoutingView, facts_for, scoped_weights};
use super::stamps::StampsAdapter;
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;
use async_trait::async_trait;
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::sections::router_weights::Group;
use betterlite_config::sections::routing_groups::{RoutingGroupSettings, RoutingGroupsSettings};
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_core::message_utilities::prompt_cache_checks::PromptCacheSettings;
use betterlite_error::envelope::WireField;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_logging::logging_metadata::base64::Base64Truncator;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::cache_accounting::dialect::ModelFacts;
use betterlite_prompts::cache_defaults::CacheFacts;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::prompt_affinity::cache::{PinCache, store_pin};
use betterlite_router::prompt_affinity::service::{
    InjectionDefaults, PromptAffinity, PromptAffinityDependencies, TokenGate,
};
use betterlite_router::router_core::pipeline::{self, Resolved, StrategyRoute};
use betterlite_router::router_core::route::{
    PromptInputs, RouteContext, RouteKind, RoutePolicy, RouteRequest,
};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::routing_plugins::error::PluginCallError;
use betterlite_router::routing_plugins::{RoutingContext, RoutingPlugin};
use betterlite_router::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use betterlite_router::static_eligibility::optional::DeploymentPreCallCheck;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::strategy_dispatch::groups::{RoutingGroups, RoutingScope};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::StrategyOverride;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_completion::ports::{ErrorStamps as _, FallbackRuns as _, Routing as _};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, Deployment, FallbackRun, RouterError, Selection,
};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::Number;
use std::collections::{BTreeMap, BTreeSet};
use std::future::pending;
use std::sync::{Arc, Mutex};
const NO_ROUTER: &str = "No models configured on proxy";
const PINNED: &str = r#"[{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#;
const UNTAGGED_CONTENT: &str = "untagged enum Content";
const EXPECTED_MESSAGE: &str = "expected struct Message";
fn first_deployment(router: &ProxyRouter) -> Deployment {
    sdk_deployment(router.catalog_snapshot().models.first().unwrap())
}
fn adapter(router: Arc<ProxyRouter>) -> RoutingAdapter {
    RoutingAdapter {
        source: Arc::new(router),
        config: Arc::new(routing_config(Vec::new(), Arc::new(Cooldowns::default()))),
    }
}
pub(crate) fn routed<T: RouteServices + 'static>(
    router: Arc<ProxyRouter>,
    services: T,
) -> RoutingAdapter {
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.services = Arc::new(services);
    RoutingAdapter {
        source: router,
        config: Arc::new(config),
    }
}
fn prepare_pick(router: &ProxyRouter, context: &RouteContext<'_>) -> (StrategyDispatch, Resolved) {
    let snapshot = router.catalog_snapshot();
    let aliases: BTreeMap<String, String> = router.model_group_aliases().into_iter().collect();
    let model_alias = BTreeMap::new();
    let view = RoutingView {
        router,
        snapshot: &snapshot,
    };
    let catalog = CatalogResolver {
        catalog: &snapshot,
        model_group_alias: &aliases,
        model_alias_map: &model_alias,
        view: &view,
    };
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None).unwrap();
    let groups = RoutingGroups::default();
    let shadowing = BTreeSet::new();
    let mut route = StrategyRoute {
        dispatch: &mut dispatch,
        override_strategy: StrategyOverride::Absent,
        scope: RoutingScope {
            groups: &groups,
            shadowing: &shadowing,
        },
    };
    let resolved = pipeline::prepare(&catalog, context, &mut route).unwrap();
    (dispatch, resolved)
}
// B016's pipeline run straight over the catalog: the pick each selection adapter has to agree with.
async fn router_pick(router: &ProxyRouter, request: &RequestMap, skipped: &[String]) -> String {
    let messages = request.get("messages").cloned().unwrap();
    let facts = facts_for(
        &Selection("chat", &messages, None, request, None, None),
        request,
    );
    let route_request = RouteRequest {
        model: "chat",
        facts: &facts,
        authority: Authority::default(),
        environment: None,
        specific_deployment: false,
        affinity: None,
        excluded_deployment_ids: &[],
        retry_skipped_deployment_ids: skipped,
        scoped_weights: None,
    };
    let context = RouteContext {
        request: &route_request,
        services: &Services,
        limits: &Unlimited,
        params: &Unknown,
        policy: RoutePolicy {
            enable_pre_call_checks: true,
            drop_params: false,
            prompt: PromptInputs::default(),
            kind: RouteKind::Selection,
        },
        clients: None,
        catalog: None,
    };
    let (mut dispatch, resolved) = prepare_pick(router, &context);
    let mut random = StdRng::seed_from_u64(7);
    let attempt = pipeline::route(&context, &mut dispatch, resolved, &mut random)
        .await
        .unwrap();
    attempt.deployment.id().unwrap().to_owned()
}
#[rstest]
#[case::first_skipped("dep-a", "dep-b")]
#[case::second_skipped("dep-b", "dep-a")]
#[tokio::test]
async fn selection_matches_the_router(
    #[case] skipped: &str,
    #[case] expected: &str,
    #[values(false, true)] blocking: bool,
) {
    let router = two_deployments();
    let mut request = chat_request("chat");
    request.insert(RETRY_SKIPPED.to_owned(), Json::List(vec![text(skipped)]));
    let own = router_pick(&router, &request, &[skipped.to_owned()]).await;
    assert_eq!(own, expected);
    let routing = adapter(router);
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = if blocking {
        routing.select_sync(&selection).await
    } else {
        routing.select(&selection).await
    };
    assert_eq!(picked.unwrap().model_info.get("id"), Some(&text(&own)));
    assert!(routing.model_names_contains("chat"));
    assert!(!routing.model_names_contains("dep-a"));
    assert!(routing.has_model_id(expected));
    assert!(!routing.has_model_id("chat"));
}
#[tokio::test]
async fn selection_without_router() {
    let routing = RoutingAdapter {
        source: Arc::new(Absent),
        config: Arc::new(routing_config(Vec::new(), Arc::new(Cooldowns::default()))),
    };
    let request = chat_request("chat");
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let error = routing.select(&selection).await.unwrap_err();
    assert_eq!(error.to_string(), NO_ROUTER);
    let blocking = routing.select_sync(&selection).await.unwrap_err();
    assert_eq!(blocking.to_string(), NO_ROUTER);
    assert!(!routing.model_names_contains("chat"));
    assert!(!routing.has_model_id("dep-a"));
    assert!(!routing.blocks("chat", &text("answer"), &request));
}
fn facts_of(request: &RequestMap) -> RequestFacts {
    let messages = request.get("messages").cloned().unwrap();
    facts_for(
        &Selection("chat", &messages, None, request, None, None),
        request,
    )
}
#[rstest]
#[case::string(Some(text("eu")), Some("eu"))]
#[case::null(Some(Json::Null), None)]
#[case::boolean(Some(Json::Bool(true)), None)]
#[case::number(Some(Json::Number(Number::from(1_u8))), None)]
#[case::list(Some(Json::List(Vec::new())), None)]
#[case::object(Some(Json::Object(JsonObject::new())), None)]
#[case::absent(None, None)]
fn allowed_model_region_carries_from_the_request_string(
    #[case] value: Option<Json>,
    #[case] expected: Option<&str>,
) {
    let mut request = chat_request("chat");
    if let Some(field) = value {
        request.insert(String::from("allowed_model_region"), field);
    }
    assert_eq!(facts_of(&request).allowed_model_region.as_deref(), expected);
}
#[tokio::test]
async fn allowed_model_region_without_a_match_answers_no_deployment() {
    let mut entries = vec![
        entry("chat", "dep-eu", "openai/gpt-4o"),
        entry("chat", "dep-us", "openai/gpt-4o-mini"),
        entry("chat", "dep-none", "openai/gpt-4.1"),
    ];
    entries[0]
        .litellm_params
        .insert(String::from("region_name"), text("eu"));
    entries[1]
        .litellm_params
        .insert(String::from("region_name"), text("us"));
    let routing = adapter(Arc::new(ProxyRouter::build(parts(entries)).unwrap()));
    let mut request = chat_request("chat");
    request.insert(String::from("allowed_model_region"), text("apac"));
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let error = routing.select(&selection).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "No deployments available for selected model, Try again in 5.0 seconds. Passed model=chat. pre-call-checks=true, cooldown_list=[]"
    );
    let facts = error.no_deployment.unwrap();
    assert_eq!(facts.error_type, "rate_limit_error");
    assert!((facts.cooldown_time - 5.0_f64).abs() < f64::EPSILON);
}
fn stamped_deployment(retries: Option<Json>) -> Deployment {
    let mut params = JsonObject::from([(String::from("model"), text("openai/gpt-4o"))]);
    if let Some(value) = retries {
        params.insert(String::from("num_retries"), value);
    }
    Deployment {
        model_name: String::from("chat"),
        litellm_params: params,
        model_info: JsonObject::from([(String::from("id"), text("dep-a"))]),
    }
}
#[rstest]
#[case::number(
    Some(Json::Number(Number::from(3_u8))),
    None,
    None,
    Some(3),
    Some("dep-a")
)]
#[case::text(Some(text(" 2 ")), None, None, Some(2), Some("dep-a"))]
#[case::unreadable(Some(text("two")), None, None, None, Some("dep-a"))]
#[case::absent(None, None, None, None, Some("dep-a"))]
#[case::kwargs_model_info(None, Some("dep-kwargs"), None, None, Some("dep-kwargs"))]
#[case::already_stamped(Some(text("2")), None, Some(9), Some(9), Some("dep-first"))]
fn stamps_retries_and_failed_id(
    #[case] retries: Option<Json>,
    #[case] kwargs_id: Option<&str>,
    #[case] earlier: Option<i64>,
    #[case] expected_retries: Option<i64>,
    #[case] expected_id: Option<&str>,
) {
    let stamps = StampsAdapter {
        source: Arc::new(two_deployments()),
    };
    let mut request = chat_request("chat");
    if let Some(id) = kwargs_id {
        let info = JsonObject::from([(String::from("id"), text(id))]);
        request.insert(String::from("model_info"), Json::Object(info));
    }
    let mut error = RouterError::from(server_error());
    if let Some(count) = earlier {
        error.num_retries = Some(count);
        error.failed_deployment_id = Some(String::from("dep-first"));
    }
    stamps.stamp(&mut error, &stamped_deployment(retries), &request);
    assert_eq!(error.num_retries, expected_retries);
    assert_eq!(error.failed_deployment_id.as_deref(), expected_id);
}
#[test]
fn stamps_without_router() {
    let stamps = StampsAdapter {
        source: Arc::new(Absent),
    };
    let mut error = RouterError::from(server_error());
    let deployment = stamped_deployment(Some(text("2")));
    stamps.stamp(&mut error, &deployment, &chat_request("chat"));
    assert_eq!(error.num_retries, None);
    assert_eq!(error.failed_deployment_id, None);
}
// The router attempt in small: pick through the routing adapter, then fail the first pick the way B017 stamps it.
struct FirstPickFails {
    routing: RoutingAdapter,
    picks: Mutex<Vec<String>>,
}
#[async_trait]
impl AsyncAttempt for FirstPickFails {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let messages = request.get("messages").cloned().unwrap();
        let selection = Selection("chat", &messages, None, &request, None, None);
        let picked = self.routing.select(&selection).await?;
        let Some(Json::Text(id)) = picked.model_info.get("id") else {
            panic!("every catalog deployment has an id");
        };
        let first = {
            let mut picks = lock(&self.picks);
            picks.push(id.clone());
            picks.len() == 1
        };
        if first {
            // A 401 permits another deployment but excludes this one, while a 500 can retry the same id.
            let details =
                ResponseDetails::for_provider(String::from("unauthorized"), None, "openai");
            let mut error = RouterError::from(ErrorClass::Authentication(Box::new(details)));
            error.failed_deployment_id = Some(id.clone());
            return Err(error);
        }
        assert_eq!(
            request.get(RETRY_SKIPPED),
            Some(&Json::List(vec![text(lock(&self.picks).first().unwrap())]))
        );
        Ok(AsyncAnswer::Response(Box::new(text(id))))
    }
}
#[tokio::test]
async fn fallback_takes_second_pick() {
    let router = two_deployments();
    let fallbacks = fallbacks_adapter(Arc::clone(&router));
    let attempt = Arc::new(FirstPickFails {
        routing: adapter(router),
        picks: Mutex::new(Vec::new()),
    });
    let run = fallback_run(chat_request("chat"), Json::Null);
    let handed: Arc<dyn AsyncAttempt> = Arc::<FirstPickFails>::clone(&attempt);
    let answer = fallbacks.run(Box::new(run), handed).await.unwrap();
    let picks = lock(&attempt.picks).clone();
    assert_eq!(picks.len(), 2);
    assert_ne!(picks.first(), picks.last());
    let AsyncAnswer::Response(body) = answer else {
        panic!("the second deployment answers with a response");
    };
    assert_eq!(*body, text(picks.last().unwrap()));
}
#[rstest]
#[case::asynchronous(false, vec![(String::from("dep-a"), Some(COOLDOWN))])]
#[case::blocking(true, Vec::new())]
#[tokio::test]
async fn pre_call_limit_cools_once(
    #[case] blocking: bool,
    #[case] expected: Vec<(String, Option<Seconds>)>,
) {
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let cooldowns = Arc::new(Cooldowns::default());
    let cooldown: Arc<dyn SetCooldown> = Arc::<Cooldowns>::clone(&cooldowns);
    let check: Arc<dyn DeploymentPreCallCheck> = Arc::new(OverLimit);
    let routing = RoutingAdapter {
        source: Arc::new(router),
        config: Arc::new(routing_config(vec![check], cooldown)),
    };
    let request = chat_request("chat");
    let checked = if blocking {
        routing.check_sync(&deployment, &request).await
    } else {
        routing.check(&deployment, &request).await
    };
    let refusal = checked.unwrap_err();
    assert_eq!(refusal.to_string(), "deployment dep-a is over its limit");
    let metadata = refusal.class.metadata();
    assert_eq!(metadata.status_code, 429);
    assert_eq!(
        metadata.error_type,
        WireField::Text(String::from("throttling_error"))
    );
    assert_eq!(metadata.openai_code.as_deref(), Some("429"));
    assert_eq!(
        metadata.rate_limit_category,
        Some(RateLimitCategory::VendorRateLimit)
    );
    assert_eq!(metadata.model.as_deref(), Some("openai/gpt-4o"));
    assert_eq!(metadata.provider.as_deref(), Some(""));
    assert_eq!(*lock(&cooldowns.0), expected);
    let passing = adapter(two_deployments());
    passing.check(&deployment, &request).await.unwrap();
}
fn aliased_router() -> Arc<ProxyRouter> {
    let router_parts = parts(vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
    ]);
    with_alias(router_parts, "smart", "chat")
}
fn with_alias(mut router_parts: RouterParts, alias: &str, target: &str) -> Arc<ProxyRouter> {
    router_parts.model_group_alias.insert(
        alias.to_owned(),
        GroupAlias {
            model: target.to_owned(),
            hidden: false,
        },
    );
    Arc::new(ProxyRouter::build(router_parts).unwrap())
}
// _router_weights as the pre-call step writes it: each group gives its one deployment a weight of 1
pub(crate) fn weights_json(groups: &[(&str, &str)]) -> Json {
    let mut stored = JsonObject::new();
    for (group, id) in groups {
        let members = JsonObject::from([((*id).to_owned(), Json::Number(Number::from(1_u8)))]);
        stored.insert((*group).to_owned(), Json::Object(members));
    }
    Json::Object(stored)
}
pub(crate) fn weighted_request(model: &str, stored: Option<Json>) -> RequestMap {
    let mut request = chat_request(model);
    if let Some(weights) = stored {
        request.insert(String::from("_router_weights"), weights);
    }
    request
}
fn scoped_for(model: &str, stored: Option<Json>) -> Option<Group> {
    let request = weighted_request(model, stored);
    let selection = Selection(model, request.get("messages")?, None, &request, None, None);
    scoped_weights(&aliased_router(), &selection)
}
#[rstest]
#[case::group_name("chat")]
#[case::alias_name("smart")]
fn router_weights_read_the_group_the_alias_resolves_to(#[case] model: &str) {
    let stored = weights_json(&[("chat", "dep-b"), ("smart", "dep-a")]);
    let expected = Group::from([(String::from("dep-b"), 1.0_f64)]);
    assert_eq!(scoped_for(model, Some(stored)), Some(expected));
}
#[rstest]
#[case::text(text("weights"))]
#[case::list(Json::List(vec![weights_json(&[("chat", "dep-b")])]))]
#[case::text_weight(Json::Object(JsonObject::from([(
    String::from("chat"),
    Json::Object(JsonObject::from([(String::from("dep-b"), text("1"))])),
)])))]
fn router_weights_that_do_not_decode_are_ignored(#[case] stored: Json) {
    assert_eq!(scoped_for("chat", Some(stored)), None);
}
#[rstest]
#[case::absent(None)]
#[case::null(Some(Json::Null))]
#[case::another_group(Some(weights_json(&[("backup", "dep-b")])))]
fn router_weights_without_an_entry_for_the_group_give_none(#[case] stored: Option<Json>) {
    assert_eq!(scoped_for("smart", stored), None);
}
async fn picked_ids(routing: &RoutingAdapter, request: &RequestMap) -> BTreeSet<String> {
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("smart", &messages, None, request, None, None);
    let mut ids = BTreeSet::new();
    for _pick in 0_u8..40 {
        let picked = routing.select(&selection).await.unwrap();
        let Some(Json::Text(id)) = picked.model_info.get("id") else {
            panic!("every catalog deployment has an id");
        };
        ids.insert(id.clone());
    }
    ids
}
#[tokio::test]
async fn router_weights_send_every_selection_to_the_weighted_deployment() {
    let routing = adapter(aliased_router());
    let weighted = weighted_request("smart", Some(weights_json(&[("chat", "dep-b")])));
    assert_eq!(
        picked_ids(&routing, &weighted).await,
        BTreeSet::from([String::from("dep-b")])
    );
    let ignored = weighted_request("smart", Some(text("weights")));
    assert_eq!(
        picked_ids(&routing, &ignored).await,
        BTreeSet::from([String::from("dep-a"), String::from("dep-b")])
    );
}
#[derive(Default)]
struct MemoryPins(Mutex<BTreeMap<String, Json>>);
#[async_trait]
impl PinCache for MemoryPins {
    async fn store(&self, key: &str, value: &Json) {
        lock(&self.0).insert(key.to_owned(), value.clone());
    }
    async fn read(&self, keys: &[String]) -> Vec<Option<Json>> {
        let values = lock(&self.0);
        keys.iter().map(|key| values.get(key).cloned()).collect()
    }
}
struct Allows;
#[async_trait]
impl TokenGate for Allows {
    async fn meets_minimum(&self, _model: &str, _messages: &[Json], _minimum: Option<u64>) -> bool {
        true
    }
}
struct NoFacts;
impl ModelFacts for NoFacts {
    fn cache_breakpoint_flag(&self, _model: &str) -> Option<bool> {
        None
    }
    fn provider(&self, _model: &str) -> Option<String> {
        None
    }
}
impl CacheFacts for NoFacts {
    fn supports_prompt_caching(&self, _model: &str, _provider: &str) -> bool {
        true
    }
}
struct Pinned {
    affinity: PromptAffinity,
}
impl RouteServices for Pinned {
    fn prompt_affinity(&self) -> Option<&PromptAffinity> {
        Some(&self.affinity)
    }
}
struct Inert;
#[async_trait]
impl RoutingPlugin for Inert {
    async fn run(&self, _context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        Ok(Vec::new())
    }
}
struct Candidates;
impl RouteServices for Candidates {
    fn routing_plugins(&self) -> Vec<Arc<dyn RoutingPlugin>> {
        let plugin: Arc<dyn RoutingPlugin> = Arc::new(Inert);
        vec![plugin]
    }
}
async fn pinned_service(pinned_id: &str, listed: &[Json]) -> Pinned {
    let truncator = Base64Truncator::new(64).unwrap();
    let pins = Arc::new(MemoryPins::default());
    store_pin(pins.as_ref(), pinned_id, Some(listed), None, &truncator)
        .await
        .unwrap();
    let affinity = PromptAffinity::from(PromptAffinityDependencies {
        pins,
        gate: Arc::new(Allows),
        facts: Arc::new(NoFacts),
        catalog: Arc::new(ModelCatalog::parse(b"{}", UnknownFields::Warn).unwrap()),
        settings: PromptCacheSettings::default(),
        truncator,
        defaults: InjectionDefaults::default(),
    });
    Pinned { affinity }
}
async fn pinned_on(
    router: Arc<ProxyRouter>,
    mut request: RequestMap,
    pinned_id: &str,
    listed: Vec<Json>,
) -> (RoutingAdapter, Json, RequestMap) {
    let messages = Json::List(listed.clone());
    request.insert(String::from("messages"), messages.clone());
    let routing = routed(router, pinned_service(pinned_id, &listed).await);
    (routing, messages, request)
}
async fn pinned_chat(pinned_id: &str) -> (RoutingAdapter, Json, RequestMap) {
    let listed: Vec<Json> = serde_json::from_str(PINNED).unwrap();
    let request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    pinned_on(two_deployments(), request, pinned_id, listed).await
}
#[tokio::test]
async fn prompt_messages_pin_deployment() {
    let (routing, messages, request) = pinned_chat("dep-b").await;
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-b")));
}
#[tokio::test]
async fn asynchronous_usage_routing_skips_prompt_affinity() {
    let (mut routing, messages, request) = pinned_chat("dep-b").await;
    Arc::get_mut(&mut routing.config).unwrap().strategy = RoutingStrategy::UsageBasedRouting;
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-a")));
}
#[tokio::test]
async fn prompt_pin_cannot_override_weighted_blocking_selection() {
    let (routing, messages, request) = pinned_chat("dep-b").await;
    let selection = Selection("chat", &messages, None, &request, None, None);
    let blocking = routing.select_sync(&selection).await.unwrap();
    assert_eq!(blocking.model_info.get("id"), Some(&text("dep-a")));
    let asynchronous = routing.select(&selection).await.unwrap();
    assert_eq!(asynchronous.model_info.get("id"), Some(&text("dep-b")));
}
fn tiered_router() -> Arc<ProxyRouter> {
    let mut router_parts = parts(vec![
        entry("high", "dep-high", "openai/gpt-4o"),
        entry("low", "dep-low", "openai/gpt-4o-mini"),
    ]);
    router_parts.routing_groups = Some(Box::new(RoutingGroupsSettings {
        groups: vec![RoutingGroupSettings {
            group_name: String::from("tiered"),
            models: vec![String::from("high"), String::from("low")],
            routing_strategy: String::from("priority"),
            routing_strategy_args: None,
            model_priorities: Some(BTreeMap::from([
                (String::from("high"), 1_u64),
                (String::from("low"), 2_u64),
            ])),
        }],
    }));
    with_alias(router_parts, "tiered-alias", "tiered")
}
#[rstest]
#[case::group("tiered")]
#[case::alias("tiered-alias")]
#[tokio::test]
async fn prompt_pin_cannot_displace_a_priority_group_member(#[case] model: &str) {
    let listed: Vec<Json> = serde_json::from_str(PINNED).unwrap();
    let (routing, messages, request) =
        pinned_on(tiered_router(), chat_request(model), "dep-low", listed).await;
    let selection = Selection(model, &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-high")));
}
#[rstest]
#[case::missing_role(r#"[{"content":"hi"}]"#, 0_usize, "missing field `role`")]
#[case::content_type(r#"[{"role":"user","content":17}]"#, 0_usize, UNTAGGED_CONTENT)]
#[case::untyped(r#"[{"role":"user","content":[{}]}]"#, 0_usize, UNTAGGED_CONTENT)]
#[case::only_non_objects(r#"[7,8]"#, 0_usize, EXPECTED_MESSAGE)]
#[case::second(r#"[{"role":"user","content":"hi"},7]"#, 1_usize, EXPECTED_MESSAGE)]
#[tokio::test]
async fn malformed_messages_are_reported_with_their_field(
    #[case] source: &str,
    #[case] index: usize,
    #[case] reason: &str,
) {
    let messages: Json = serde_json::from_str(source).unwrap();
    let routing = adapter(two_deployments());
    let request = weighted_request("chat", None);
    let selection = Selection("chat", &messages, None, &request, None, None);
    let error = routing.select(&selection).await.unwrap_err();
    let shown = error.to_string();
    assert!(shown.contains("request field messages"), "{shown}");
    let needle = format!("index {index}");
    assert!(shown.contains(needle.as_str()), "{shown}");
    assert!(shown.contains(reason), "{shown}");
}
#[rstest]
#[case::system_text(
    r#"[{"role":"system","content":"policy"},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#
)]
#[case::system_parts(
    r#"[{"role":"system","content":[{"type":"text","text":"policy"}]},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#
)]
#[case::system_string_list(
    r#"[{"role":"system","content":["policy"]},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#
)]
#[case::developer_string_list(
    r#"[{"role":"developer","content":["policy",{"type":"text","text":"rules"}]},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#
)]
#[case::system_object_without_type(
    r#"[{"role":"system","content":[{"text":"policy"}]},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#
)]
#[case::user_parts(
    r#"[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]"#
)]
#[tokio::test]
async fn supported_message_shapes_reach_the_prompt_affinity(#[case] source: &str) {
    let listed: Vec<Json> = serde_json::from_str(source).unwrap();
    let request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    let (routing, messages, request) = pinned_on(two_deployments(), request, "dep-b", listed).await;
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-b")));
    let typed = typed_messages(&messages, &request).unwrap().unwrap();
    assert!(typed[0].content.is_some());
}
#[tokio::test]
async fn a_message_with_null_content_or_name_routes() {
    let messages: Json = serde_json::from_str(
        r#"[{"role":"assistant","content":null,"name":null},{"role":"user","content":"hi"}]"#,
    )
    .unwrap();
    let routing = adapter(two_deployments());
    let request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-a")));
}
#[rstest]
#[case::null(Json::Null)]
#[case::text(text("prompt"))]
#[case::object(Json::Object(JsonObject::new()))]
#[case::boolean(Json::Bool(true))]
#[case::number(Json::Number(Number::from(1_u8)))]
#[case::embedding_inputs(Json::List(vec![text("one"), text("two")]))]
#[case::empty_list(Json::List(Vec::new()))]
#[tokio::test]
async fn non_message_selection_inputs_route_without_messages(#[case] input: Json) {
    let routing = adapter(two_deployments());
    let mut request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    request.shift_remove("messages");
    assert!(typed_messages(&input, &request).unwrap().is_none());
    let selection = Selection("chat", &input, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-a")));
}
#[tokio::test]
async fn request_kwargs_filter_pool() {
    let mut request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    let metadata = JsonObject::from([(
        String::from("_routing_plugin_candidate_models"),
        Json::List(vec![text("openai/gpt-4o-mini")]),
    )]);
    request.insert(String::from("metadata"), Json::Object(metadata));
    let routing = routed(two_deployments(), Candidates);
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-b")));
}
#[tokio::test]
async fn configured_plugins_refuse_synchronous_selection() {
    let mut routing = routed(two_deployments(), Candidates);
    let request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let error = routing.select_sync(&selection).await.unwrap_err();
    assert!(error.to_string().contains("routing-plugin pipeline"));
    Arc::get_mut(&mut routing.config).unwrap().strategy = RoutingStrategy::UsageBasedRouting;
    let legacy = routing.select(&selection).await.unwrap_err();
    assert!(legacy.to_string().contains("routing-plugin pipeline"));
}
fn fallback_run(request: RequestMap, fallbacks: Json) -> FallbackRun {
    FallbackRun {
        request,
        fallbacks,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    }
}
fn fallback_chain(model: &str, targets: Vec<Json>) -> Json {
    let chain = JsonObject::from([(String::from(model), Json::List(targets))]);
    Json::List(vec![Json::Object(chain)])
}
fn backup_chain() -> Json {
    fallback_chain("chat", vec![text("backup")])
}
fn ordered(mut model: ModelEntry, order: u8) -> ModelEntry {
    let params = &mut model.litellm_params;
    params.insert(String::from("order"), Json::Number(Number::from(order)));
    model
}
fn targeted_request(order: u8) -> RequestMap {
    let mut request = chat_request("chat");
    request.insert(
        String::from("_target_order"),
        Json::Number(Number::from(order)),
    );
    request
}
fn generic_adapter(router: Arc<ProxyRouter>) -> GenericFallbacksAdapter {
    let config = fallbacks_adapter(Arc::clone(&router)).config;
    GenericFallbacksAdapter {
        source: Arc::new(router),
        config,
    }
}
async fn failed_run(
    adapter: &GenericFallbacksAdapter,
    run: FallbackRun,
    attempt: Arc<ScriptedAttempt>,
) -> GenericError {
    match GenericFallbacks::run(adapter, Box::new(run), attempt).await {
        Ok(_) => panic!("the run fails"),
        Err(error) => error,
    }
}
fn upstream_status(status: u16, body: &'static [u8]) -> GenericError {
    GenericError::from(PassthroughCallError::UpstreamStatus {
        status,
        headers: Vec::new(),
        body: bytes::Bytes::from_static(body),
    })
}
#[derive(Clone, Copy)]
enum AttemptMode {
    Chain,
    Retry400,
    Exhausted,
    Ordered,
    TimeoutRetry,
}
struct ScriptedAttempt(AttemptMode, Mutex<Vec<RequestMap>>);
#[async_trait]
impl GenericAttempt for ScriptedAttempt {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        let backup = request.get("model") == Some(&text("backup"));
        let late = request.get("model") == Some(&text("late"));
        let ordered_target = request.contains_key("_target_order");
        let count = {
            let mut seen = lock(&self.1);
            seen.push(request);
            seen.len()
        };
        match self.0 {
            AttemptMode::Chain if backup => Err(upstream_status(429, b"backup busy")),
            AttemptMode::Chain if late => Err(upstream_status(503, b"late down")),
            AttemptMode::Chain => Err(upstream_status(429, b"primary busy")),
            AttemptMode::Retry400 if count == 1_usize => Err(upstream_status(400, b"bad request")),
            AttemptMode::Retry400 => Ok(GenericOutcome::Json(Json::Object(JsonObject::from([(
                String::from("ok"),
                text("yes"),
            )])))),
            AttemptMode::Exhausted if backup => Err(upstream_status(503, b"backup down")),
            AttemptMode::Exhausted if count == 1_usize => {
                Err(upstream_status(400, b"primary first"))
            }
            AttemptMode::Exhausted => Err(upstream_status(429, b"primary latest")),
            AttemptMode::Ordered if ordered_target => Err(upstream_status(503, b"next order down")),
            AttemptMode::Ordered => Err(upstream_status(429, b"preferred order busy")),
            AttemptMode::TimeoutRetry if count == 1_usize => {
                Err(upstream_status(429, b"primary timeout"))
            }
            AttemptMode::TimeoutRetry => pending::<Result<GenericOutcome, GenericError>>().await,
        }
    }
}
#[tokio::test]
async fn upstream_status_400_retries_to_next_attempt() {
    let adapter = generic_adapter(two_deployments());
    let attempt = Arc::new(ScriptedAttempt(AttemptMode::Retry400, Mutex::default()));
    let run = fallback_run(chat_request("chat"), Json::Null);
    let answer = GenericFallbacks::run(&adapter, Box::new(run), Arc::clone(&attempt))
        .await
        .unwrap();
    assert_eq!(lock(&attempt.1).len(), 2);
    let GenericOutcome::Json(Json::Object(fields)) = answer else {
        panic!("the retried attempt answers with an object");
    };
    assert_eq!(fields.get("ok"), Some(&text("yes")));
}
fn assert_upstream_failure(error: GenericError, expected_status: u16, expected_body: &[u8]) {
    let GenericError::Failed(failed) = error else {
        panic!("the walk keeps the generic failure");
    };
    let FailureCause::Passthrough(PassthroughCallError::UpstreamStatus { status, body, .. }) =
        failed.cause
    else {
        panic!("the upstream status survives the walk");
    };
    assert_eq!(status, expected_status);
    assert_eq!(&*body, expected_body);
}
#[tokio::test]
async fn exhausted_ordered_fallback_keeps_latest_upstream_status() {
    let first = ordered(entry("chat", "dep-a", "openai/gpt-4o"), 1_u8);
    let second = ordered(entry("chat", "dep-b", "openai/gpt-4o-mini"), 2_u8);
    let backup = entry("backup", "dep-c", "openai/gpt-4.1");
    let router = ProxyRouter::build(parts(vec![first, second, backup])).unwrap();
    let adapter = generic_adapter(Arc::new(router));
    let attempt = Arc::new(ScriptedAttempt(AttemptMode::Exhausted, Mutex::default()));
    let run = fallback_run(targeted_request(2_u8), backup_chain());
    let resumed = run.clone();
    let error = failed_run(&adapter, run, Arc::clone(&attempt)).await;
    assert_upstream_failure(error, 503, b"backup down");
    let failure = adapter
        .walk(
            Box::new(resumed),
            Arc::clone(&attempt),
            Some(server_error()),
        )
        .await
        .err()
        .unwrap();
    assert_upstream_failure(failure, 503, b"backup down");
}
#[tokio::test]
async fn ordinary_fallback_exhaustion_restores_primary_upstream_status() {
    let adapter = generic_adapter(with_backup());
    let attempt = Arc::new(ScriptedAttempt(AttemptMode::Exhausted, Mutex::default()));
    let run = fallback_run(chat_request("chat"), backup_chain());
    let error = failed_run(&adapter, run, Arc::clone(&attempt)).await;
    let models: Vec<Json> = lock(&attempt.1)
        .iter()
        .map(|request| request.get("model").cloned().unwrap_or(Json::Null))
        .collect();
    assert_eq!(models, vec![text("chat"), text("chat"), text("backup")]);
    assert_upstream_failure(error, 429, b"primary latest");
}
#[tokio::test]
async fn ordered_primary_keeps_ordinary_fallback_failure() {
    let first = ordered(entry("chat", "dep-a", "openai/gpt-4o"), 1_u8);
    let second = ordered(entry("chat", "dep-b", "openai/gpt-4o-mini"), 2_u8);
    let backup = entry("backup", "dep-c", "openai/gpt-4.1");
    let late = entry("late", "dep-d", "openai/gpt-4.1-mini");
    let router = ProxyRouter::build(parts(vec![first, second, backup, late])).unwrap();
    let adapter = generic_adapter(Arc::new(router));
    let attempt = Arc::new(ScriptedAttempt(AttemptMode::Chain, Mutex::default()));
    let chain: Json = serde_json::from_str(r#"[{"chat":["backup"]},{"backup":["late"]}]"#).unwrap();
    let run = fallback_run(chat_request("chat"), chain);
    let error = failed_run(&adapter, run, Arc::clone(&attempt)).await;
    assert_upstream_failure(error, 429, b"backup busy");
}
#[tokio::test]
async fn exhausted_order_fallback_keeps_the_latest_failure() {
    let first = ordered(entry("chat", "dep-a", "openai/gpt-4o"), 1_u8);
    let second = ordered(entry("chat", "dep-b", "openai/gpt-4o-mini"), 2_u8);
    let router = ProxyRouter::build(parts(vec![first, second])).unwrap();
    let adapter = generic_adapter(Arc::new(router));
    let attempt = Arc::new(ScriptedAttempt(AttemptMode::Ordered, Mutex::default()));
    let error = failed_run(
        &adapter,
        fallback_run(chat_request("chat"), Json::Null),
        Arc::clone(&attempt),
    )
    .await;
    assert_upstream_failure(error, 503, b"next order down");
    let latest = failed_run(
        &adapter,
        fallback_run(targeted_request(2_u8), Json::Null),
        Arc::clone(&attempt),
    )
    .await;
    assert_upstream_failure(latest, 503, b"next order down");
}
#[tokio::test]
async fn nested_order_fallback_restores_the_primary_upstream_status() {
    let first = ordered(entry("backup", "dep-c", "openai/gpt-4.1"), 1_u8);
    let second = ordered(entry("backup", "dep-d", "openai/gpt-4.1-mini"), 2_u8);
    let mut entries = vec![entry("chat", "dep-a", "openai/gpt-4o")];
    entries.extend([first, second]);
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    let adapter = generic_adapter(router);
    let attempt = Arc::new(ScriptedAttempt(AttemptMode::Exhausted, Mutex::default()));
    let run = fallback_run(chat_request("chat"), backup_chain());
    let error = failed_run(&adapter, run, Arc::clone(&attempt)).await;
    assert!(lock(&attempt.1).iter().any(|request| {
        request.get("model") == Some(&text("backup")) && request.contains_key("_target_order")
    }));
    assert_upstream_failure(error, 429, b"primary latest");
}
#[tokio::test]
async fn single_order_group_restores_the_primary_upstream_status() {
    let primary = ordered(entry("chat", "dep-a", "openai/gpt-4o"), 1_u8);
    let router = Arc::new(ProxyRouter::build(parts(vec![primary])).unwrap());
    let adapter = generic_adapter(router);
    let attempt = Arc::new(ScriptedAttempt(AttemptMode::Ordered, Mutex::default()));
    let target: Json = serde_json::from_str(r#"{"model":"chat","_target_order":1}"#).unwrap();
    let run = fallback_run(chat_request("chat"), fallback_chain("chat", vec![target]));
    let error = failed_run(&adapter, run, Arc::clone(&attempt)).await;
    assert!(lock(&attempt.1).iter().any(|request| {
        request.get("model") == Some(&text("chat")) && request.contains_key("_target_order")
    }));
    assert_upstream_failure(error, 429, b"preferred order busy");
}
#[tokio::test]
async fn retry_timeout_supersedes_a_primary_upstream_failure() {
    let mut adapter = generic_adapter(two_deployments());
    Arc::get_mut(&mut adapter.config).unwrap().timeouts.timeout = TimeoutSeconds(0.5_f64);
    let attempt = Arc::new(ScriptedAttempt(AttemptMode::TimeoutRetry, Mutex::default()));
    let run = fallback_run(chat_request("chat"), Json::Null);
    let error = failed_run(&adapter, run, Arc::clone(&attempt)).await;
    assert_eq!(lock(&attempt.1).len(), 2);
    let GenericError::Failed(failed) = error else {
        panic!("the walk keeps the generic failure");
    };
    let FailureCause::Class(ErrorClass::Timeout(details)) = failed.cause else {
        panic!("the retry deadline is the terminal failure");
    };
    assert_eq!(details.original_status.0, 408_u16);
}
