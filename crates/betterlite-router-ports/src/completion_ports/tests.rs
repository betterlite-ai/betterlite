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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::sections::router_weights::Group;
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

use self::support::{
    Absent, COOLDOWN, Cooldowns, OverLimit, Services, Unknown, Unlimited, chat_request, entry,
    fallbacks_adapter, lock, parts, routing_config, server_error, text, two_deployments,
};
use super::errors::{RETRY_SKIPPED, sdk_deployment};
use super::routing::RoutingAdapter;
use super::routing_helpers::{RoutingView, facts_for, scoped_weights};
use super::stamps::StampsAdapter;
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::proxy_router::router::ProxyRouter;

const NO_ROUTER: &str = "No models configured on proxy";

fn first_deployment(router: &ProxyRouter) -> Deployment {
    sdk_deployment(router.catalog_snapshot().models.first().unwrap())
}

fn adapter(router: Arc<ProxyRouter>) -> RoutingAdapter {
    RoutingAdapter {
        source: Arc::new(router),
        config: Arc::new(routing_config(Vec::new(), Arc::new(Cooldowns::default()))),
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
    let run = FallbackRun {
        request: chat_request("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    };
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

// The chat group behind a smart alias, so a request may name either
fn aliased_router() -> Arc<ProxyRouter> {
    let mut router_parts = parts(vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
    ]);
    router_parts.model_group_alias.insert(
        String::from("smart"),
        GroupAlias {
            model: String::from("chat"),
            hidden: false,
        },
    );
    Arc::new(ProxyRouter::build(router_parts).unwrap())
}

// _router_weights as the pre-call step writes it: each group gives its one deployment a weight of 1
fn weights_json(groups: &[(&str, &str)]) -> Json {
    let mut stored = JsonObject::new();
    for (group, id) in groups {
        let members = JsonObject::from([((*id).to_owned(), Json::Number(Number::from(1_u8)))]);
        stored.insert((*group).to_owned(), Json::Object(members));
    }
    Json::Object(stored)
}

fn weighted_request(model: &str, stored: Option<Json>) -> RequestMap {
    let mut request = chat_request(model);
    if let Some(weights) = stored {
        request.insert(String::from("_router_weights"), weights);
    }
    request
}

fn scoped_for(model: &str, stored: Option<Json>) -> Option<Group> {
    let request = weighted_request(model, stored);
    let messages = request.get("messages")?;
    let selection = Selection(model, messages, None, &request, None, None);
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

#[tokio::test]
async fn prompt_messages_pin_deployment() {
    let listed: Vec<Json> = serde_json::from_str(
        r#"[{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#,
    )
    .unwrap();
    let messages = Json::List(listed.clone());
    let truncator = Base64Truncator::new(64).unwrap();
    let pins = Arc::new(MemoryPins::default());
    store_pin(pins.as_ref(), "dep-b", Some(&listed), None, &truncator)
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
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.services = Arc::new(Pinned { affinity });
    let routing = RoutingAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(config),
    };
    let mut request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    request.insert(String::from("messages"), messages.clone());
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-b")));
}

#[tokio::test]
async fn request_kwargs_filter_pool() {
    let mut request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    let metadata = JsonObject::from([(
        String::from("_routing_plugin_candidate_models"),
        Json::List(vec![text("openai/gpt-4o-mini")]),
    )]);
    request.insert(String::from("metadata"), Json::Object(metadata));
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.services = Arc::new(Candidates);
    let routing = RoutingAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(config),
    };
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-b")));
}

struct Down;

#[async_trait]
impl GenericAttempt for Down {
    async fn call(&self, _request: RequestMap) -> Result<GenericOutcome, GenericError> {
        Err(GenericError::from(FailureCause::Class(server_error())))
    }
}

#[tokio::test]
async fn plain_error_keeps_retry_stamps() {
    let fallbacks = fallbacks_adapter(two_deployments());
    let adapter = GenericFallbacksAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::clone(&fallbacks.config),
    };
    let attempt: Arc<dyn GenericAttempt> = Arc::new(Down);
    let run = FallbackRun {
        request: chat_request("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    };
    let error = GenericFallbacks::run(&adapter, Box::new(run), attempt)
        .await
        .err()
        .unwrap();
    let GenericError::Failed(failed) = error else {
        panic!("the walk keeps the generic failure");
    };
    let FailureCause::Class(ErrorClass::InternalServer(details)) = failed.cause else {
        panic!("the internal server error survives the walk");
    };
    assert_eq!(details.max_retries, Some(1_u32));
}
