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
    Absent, COOLDOWN, Cooldowns, OverLimit, Services, chat_request, entry, fallbacks_adapter, lock,
    parts, routing_config, server_error, text, two_deployments, with_backup,
};
use super::errors::{RETRY_SKIPPED, integer, sdk_deployment, text as request_text};
use super::routing::RoutingAdapter;
use super::routing::{eligibility::SyncRouteServices, route_inputs::typed_messages};
use super::routing_helpers::{facts_for, scoped_weights};
use super::stamps::StampsAdapter;
use crate::call_ports::fallbacks::GenericFallbacksAdapter as Adapter;
use crate::proxy_router::{parts::RouterParts, router::ProxyRouter};
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_config::sections::router_weights::Group;
use betterlite_config::sections::routing_groups::{RoutingGroupSettings, RoutingGroupsSettings};
use betterlite_config::sections::{deployment_catalog::GroupAlias, local_ttl_cache};
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_core::message_utilities::prompt_cache_checks::PromptCacheSettings;
use betterlite_error::error::{ErrorClass, ErrorContext, details::ResponseDetails};
use betterlite_error::{envelope::WireField, rate_limit::RateLimitCategory};
use betterlite_logging::logging_metadata::base64::Base64Truncator;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_prompts::{cache_accounting::dialect::ModelFacts, cache_defaults::CacheFacts};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::cooldown_state::filter::HealthInputs;
use betterlite_router::generalization_integration::model_generalizations::ModelGeneralizations;
use betterlite_router::prompt_affinity::cache::{PinCache, store_pin};
use betterlite_router::prompt_affinity::service::{
    InjectionDefaults, PromptAffinity, PromptAffinityDependencies, TokenGate,
};
use betterlite_router::router_core::services::HealthInputsFuture;
use betterlite_router::router_core::services::{CoolingDeploymentsFuture, RouteServices};
use betterlite_router::routing_groups::group::RoutingGroup;
use betterlite_router::routing_plugins::{RoutingContext, RoutingPlugin, error::PluginCallError};
use betterlite_router::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use betterlite_router::routing_value_store::local_store;
use betterlite_router::static_eligibility::optional::DeploymentPreCallCheck;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::{least_busy::LeastBusy, static_eligibility::rpm::RpmUsage};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::ports::{ErrorStamps as _, FallbackRuns as _, Routing as _};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, Deployment, FallbackRun as Run, RouterError, Selection,
};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks as _};
use rstest::rstest;
use serde_json::Number;
use std::collections::{BTreeMap, BTreeSet};
use std::future::{pending, ready};
use std::ptr::addr_eq;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
type CoolingFuture<'read> = CoolingDeploymentsFuture<'read>;
const NO_ROUTER: &str = "No models configured on proxy";
const PINNED: &str = r#"[{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#;
const SYSTEM_TEXT: &str = r#"[{"role":"system","content":"policy"},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#;
const SYSTEM_PARTS: &str = r#"[{"role":"system","content":[{"type":"text","text":"policy"}]},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#;
const SYSTEM_STRINGS: &str = r#"[{"role":"system","content":["policy"]},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#;
const DEVELOPER_STRINGS: &str = r#"[{"role":"developer","content":["policy",{"type":"text","text":"rules"}]},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#;
const SYSTEM_UNTYPED: &str = r#"[{"role":"system","content":[{"text":"policy"}]},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]"#;
const USER_PARTS: &str = r#"[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]"#;
const NULL_MESSAGE: &str =
    r#"[{"role":"assistant","content":null,"name":null},{"role":"user","content":"hi"}]"#;
pub(crate) const ORDERED_TAGS: &str = "chat:0,chat:0,chat:2,chat:2,backup:0,backup:0,late:0,late:0";
pub(crate) const UNTAGGED_CONTENT: &str = "untagged enum Content";
pub(crate) const EXPECTED_MESSAGE: &str = "expected struct Message";
fn first_deployment(router: &ProxyRouter) -> Deployment {
    let snapshot = router.catalog_snapshot();
    let first = snapshot.models.first().unwrap();
    sdk_deployment(first)
}
fn adapter<R: RouterSource + 'static>(router: R) -> RoutingAdapter {
    let source = Arc::new(router);
    let config = Arc::new(routes::plain_config());
    RoutingAdapter { source, config }
}
pub(crate) fn routed<T: RouteServices + 'static>(
    router: Arc<ProxyRouter>,
    services: T,
) -> RoutingAdapter {
    let mut routing = adapter(router);
    Arc::get_mut(&mut routing.config).unwrap().services = Arc::new(services);
    routing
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
    let routing = adapter(two_deployments());
    let mut request = chat_request("chat");
    request.insert(RETRY_SKIPPED.to_owned(), Json::List(vec![text(skipped)]));
    let selection = Selection("chat", &request["messages"], None, &request, None, None);
    let picked = if blocking {
        routing.select_sync(&selection).await
    } else {
        routing.select(&selection).await
    };
    assert!(picked.unwrap().model_info.get("id") == Some(&text(expected)));
    assert!(routing.model_names_contains("chat") && !routing.model_names_contains("dep-a"));
    assert!(routing.has_model_id(expected) && !routing.has_model_id("chat"));
}
#[tokio::test]
async fn selection_without_router() {
    let routing = adapter(Absent);
    let request = chat_request("chat");
    let selection = Selection("chat", &request["messages"], None, &request, None, None);
    let error = routing.select(&selection).await.unwrap_err();
    assert_eq!(error.to_string(), NO_ROUTER);
    let blocking = routing.select_sync(&selection).await.unwrap_err();
    assert_eq!(blocking.to_string(), NO_ROUTER);
    assert!(!routing.model_names_contains("chat") && !routing.has_model_id("dep-a"));
    assert!(!routing.blocks("chat", &text("answer"), &request));
}
fn facts_of(request: &RequestMap) -> RequestFacts {
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, request, None, None);
    facts_for(&selection, request)
}
#[rstest]
#[case::string(Some(text("eu")), Some("eu"))]
#[case::null(Some(Json::Null), None)]
#[case::boolean(Some(Json::Bool(true)), None)]
#[case::number(Some(json_number(1_u8)), None)]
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
    let eu = &mut entries[0].litellm_params;
    eu.insert(String::from("region_name"), text("eu"));
    let us = &mut entries[1].litellm_params;
    us.insert(String::from("region_name"), text("us"));
    let routing = adapter(Arc::new(ProxyRouter::build(parts(entries)).unwrap()));
    let mut request = chat_request("chat");
    request.insert(String::from("allowed_model_region"), text("apac"));
    let selection = Selection("chat", &request["messages"], None, &request, None, None);
    let error = routing.select(&selection).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "No deployments available for selected model, Try again in 5.0 seconds. Passed model=chat. pre-call-checks=true, cooldown_list=[]"
    );
    let facts = error.no_deployment.unwrap();
    assert_eq!(facts.error_type, "rate_limit_error");
    assert_eq!(facts.cooldown_time.to_bits(), 5.0_f64.to_bits());
}
fn json_number(value: u8) -> Json {
    Json::Number(Number::from(value))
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
#[case::number(Some(json_number(3_u8)), None, None, Some(3), Some("dep-a"))]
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
    assert!(error.num_retries.is_none() && error.failed_deployment_id.is_none());
}
// The router attempt in small: pick through the routing adapter, then fail the first pick the way B017 stamps it.
struct FirstPickFails(RoutingAdapter, Mutex<Vec<String>>);
#[async_trait]
impl AsyncAttempt for FirstPickFails {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let messages = request.get("messages").cloned().unwrap();
        let selection = Selection("chat", &messages, None, &request, None, None);
        let picked = self.0.select(&selection).await?;
        let id = request_text(&picked.model_info, "id").unwrap();
        let mut picks = lock(&self.1);
        picks.push(id.to_owned());
        if picks.len() == 1 {
            // A 401 permits another deployment but excludes this one, while a 500 can retry the same id.
            let details =
                ResponseDetails::for_provider(String::from("unauthorized"), None, "openai");
            let mut error = RouterError::from(ErrorClass::Authentication(Box::new(details)));
            error.failed_deployment_id = Some(id.to_owned());
            return Err(error);
        }
        let skipped = Json::List(vec![text(picks.first().unwrap())]);
        assert_eq!(request.get(RETRY_SKIPPED), Some(&skipped));
        Ok(AsyncAnswer::Response(Box::new(text(id))))
    }
}
#[tokio::test]
async fn fallback_takes_second_pick() {
    let router = two_deployments();
    let fallbacks = fallbacks_adapter(Arc::clone(&router));
    let attempt = Arc::new(FirstPickFails(adapter(router), Mutex::new(Vec::new())));
    let run = fallback_run(chat_request("chat"), Json::Null);
    let handed: Arc<dyn AsyncAttempt> = Arc::<FirstPickFails>::clone(&attempt);
    let answer = fallbacks.run(Box::new(run), handed).await.unwrap();
    let picks = lock(&attempt.1);
    assert!(picks.len() == 2_usize && picks.first() != picks.last());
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
    let config = Arc::new(routing_config(vec![check], cooldown));
    let source = Arc::new(router);
    let routing = RoutingAdapter { source, config };
    let request = chat_request("chat");
    let checked = if blocking {
        routing.check_sync(&deployment, &request).await
    } else {
        routing.check(&deployment, &request).await
    };
    let refusal = checked.unwrap_err();
    assert_eq!(refusal.to_string(), "deployment dep-a is over its limit");
    let meta = refusal.class.metadata();
    assert_eq!(meta.status_code, 429);
    assert!(meta.error_type == WireField::Text(String::from("throttling_error")));
    assert_eq!(meta.openai_code.as_deref(), Some("429"));
    assert!(meta.rate_limit_category == Some(RateLimitCategory::VendorRateLimit));
    assert!(meta.model.as_deref() == Some("openai/gpt-4o") && meta.provider.as_deref() == Some(""));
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
        let members = JsonObject::from([((*id).to_owned(), json_number(1_u8))]);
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
#[case::group_name("chat", Some(weights_json(&[("chat", "dep-b"), ("smart", "dep-a")])), Some("dep-b"))]
#[case::alias_name("smart", Some(weights_json(&[("chat", "dep-b"), ("smart", "dep-a")])), Some("dep-b"))]
#[case::weights_text("chat", Some(text("weights")), None)]
#[case::weights_list("chat", Some(Json::List(vec![weights_json(&[("chat", "dep-b")])])), None)]
#[case::text_weight("chat", Some(serde_json::from_str(r#"{"chat":{"dep-b":"1"}}"#).unwrap()), None)]
#[case::absent("smart", None, None)]
#[case::null("smart", Some(Json::Null), None)]
#[case::another_group("smart", Some(weights_json(&[("backup", "dep-b")])), None)]
fn router_weights(#[case] model: &str, #[case] stored: Option<Json>, #[case] want: Option<&str>) {
    assert!(scoped_for(model, stored) == want.map(|id| Group::from([(id.to_owned(), 1.0_f64)])));
}
async fn picked_ids(routing: &RoutingAdapter, request: &RequestMap) -> BTreeSet<String> {
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("smart", &messages, None, request, None, None);
    let mut ids = BTreeSet::new();
    for _pick in 0_u8..40 {
        let picked = routing.select(&selection).await.unwrap();
        let id = request_text(&picked.model_info, "id").unwrap();
        ids.insert(id.to_owned());
    }
    ids
}
#[tokio::test]
async fn router_weights_send_every_selection_to_the_weighted_deployment() {
    let routing = adapter(aliased_router());
    let weighted = weighted_request("smart", Some(weights_json(&[("chat", "dep-b")])));
    assert!(picked_ids(&routing, &weighted).await == BTreeSet::from([String::from("dep-b")]));
    let ignored = weighted_request("smart", Some(text("weights")));
    let both = BTreeSet::from([String::from("dep-a"), String::from("dep-b")]);
    assert!(picked_ids(&routing, &ignored).await == both);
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
impl ModelFacts for Allows {
    fn cache_breakpoint_flag(&self, _model: &str) -> Option<bool> {
        None
    }
    fn provider(&self, _model: &str) -> Option<String> {
        None
    }
}
impl CacheFacts for Allows {
    fn supports_prompt_caching(&self, _model: &str, _provider: &str) -> bool {
        true
    }
}
struct Pinned(PromptAffinity);
impl RouteServices for Pinned {
    fn prompt_affinity(&self) -> Option<&PromptAffinity> {
        Some(&self.0)
    }
}
struct CountingPlugin(AtomicUsize);
#[async_trait]
impl RoutingPlugin for CountingPlugin {
    async fn run(&self, _context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(Vec::new())
    }
}
pub(crate) struct Candidates;
impl RouteServices for Candidates {
    fn routing_plugins(&self) -> Vec<Arc<dyn RoutingPlugin>> {
        vec![Arc::new(CountingPlugin(AtomicUsize::new(0)))]
    }
}
async fn pinned_on(
    router: Arc<ProxyRouter>,
    mut request: RequestMap,
    pinned_id: &str,
    source: &str,
) -> (RoutingAdapter, Json, RequestMap) {
    let listed: Vec<Json> = serde_json::from_str(source).unwrap();
    let truncator = Base64Truncator::new(64).unwrap();
    let pins = Arc::new(MemoryPins::default());
    let stored = store_pin(pins.as_ref(), pinned_id, Some(&listed), None, &truncator);
    stored.await.unwrap();
    let affinity = Pinned(PromptAffinity::from(PromptAffinityDependencies {
        pins,
        gate: Arc::new(Allows),
        facts: Arc::new(Allows),
        catalog: Arc::new(ModelCatalog::parse(b"{}", UnknownFields::Warn).unwrap()),
        settings: PromptCacheSettings::default(),
        truncator,
        defaults: InjectionDefaults::default(),
    }));
    let messages = Json::List(listed);
    request.insert(String::from("messages"), messages.clone());
    let routing = routed(router, affinity);
    (routing, messages, request)
}
async fn picked_id(routing: &RoutingAdapter, messages: &Json, request: &RequestMap) -> Json {
    let selection = Selection("chat", messages, None, request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    picked.model_info.get("id").cloned().unwrap()
}
#[tokio::test]
async fn prompt_messages_pin_deployment() {
    let initial = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    let (mut routing, messages, request) =
        pinned_on(two_deployments(), initial, "dep-b", PINNED).await;
    let selection = Selection("chat", &messages, None, &request, None, None);
    let pinned = routing.select(&selection).await.unwrap();
    assert_eq!(pinned.model_info.get("id"), Some(&text("dep-b")));
    let blocking = routing.select_sync(&selection).await.unwrap();
    assert_eq!(blocking.model_info.get("id"), Some(&text("dep-a")));
    let null_messages: Json = serde_json::from_str(NULL_MESSAGE).unwrap();
    let mut null_request = request.clone();
    null_request.insert(String::from("messages"), null_messages.clone());
    assert!(picked_id(&routing, &null_messages, &null_request).await == text("dep-a"));
    Arc::get_mut(&mut routing.config).unwrap().strategy = RoutingStrategy::UsageBasedRouting;
    assert!(picked_id(&routing, &messages, &request).await == text("dep-a"));
}
fn tiered_router() -> Arc<ProxyRouter> {
    let priorities = BTreeMap::from([("high".to_owned(), 1_u64), ("low".to_owned(), 2_u64)]);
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
            model_priorities: Some(priorities),
        }],
    }));
    with_alias(router_parts, "tiered-alias", "tiered")
}
#[rstest]
#[case::group("tiered")]
#[case::alias("tiered-alias")]
#[tokio::test]
async fn prompt_pin_cannot_displace_a_priority_group_member(#[case] model: &str) {
    let (routing, messages, request) =
        pinned_on(tiered_router(), chat_request(model), "dep-low", PINNED).await;
    let selection = Selection(model, &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_info.get("id"), Some(&text("dep-high")));
}
#[rstest]
#[case::system_text(SYSTEM_TEXT)]
#[case::system_parts(SYSTEM_PARTS)]
#[case::system_string_list(SYSTEM_STRINGS)]
#[case::developer_string_list(DEVELOPER_STRINGS)]
#[case::system_object_without_type(SYSTEM_UNTYPED)]
#[case::user_parts(USER_PARTS)]
#[tokio::test]
async fn supported_message_shapes_reach_the_prompt_affinity(#[case] source: &str) {
    let request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    let (routing, messages, selected) =
        pinned_on(two_deployments(), request, "dep-b", source).await;
    let picked = picked_id(&routing, &messages, &selected).await;
    assert_eq!(picked, text("dep-b"));
    let typed = typed_messages(&messages, &selected).unwrap().unwrap();
    assert!(typed[0].content.is_some());
}
#[rstest]
#[case::null(Json::Null)]
#[case::text(text("prompt"))]
#[case::embedding_inputs(Json::List(vec![text("one"), text("two")]))]
#[case::empty_list(Json::List(Vec::new()))]
#[tokio::test]
async fn non_message_selection_inputs_route_without_messages(#[case] input: Json) {
    let routing = adapter(two_deployments());
    let mut request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    request.shift_remove("messages");
    assert!(typed_messages(&input, &request).unwrap().is_none());
    assert_eq!(picked_id(&routing, &input, &request).await, text("dep-a"));
}
fn fallback_run(request: RequestMap, fallbacks: Json) -> Run {
    Run {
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
pub(crate) fn ordered(mut model: ModelEntry, order: u8) -> ModelEntry {
    let params = &mut model.litellm_params;
    params.insert(String::from("order"), json_number(order));
    model
}
fn targeted_request(order: u8) -> RequestMap {
    let mut request = chat_request("chat");
    request.insert(String::from("_target_order"), json_number(order));
    request
}
fn generic_adapter(router: Arc<ProxyRouter>) -> Adapter {
    let walk = fallbacks_adapter(router);
    let (source, config) = (walk.source, walk.config);
    Adapter { source, config }
}
pub(crate) type Scripted = Arc<ScriptedAttempt>;
pub(crate) async fn scripted(adapter: &Adapter, mode: u8, run: Run) -> (GenericError, Scripted) {
    let attempt = Arc::new(ScriptedAttempt(mode, Mutex::default()));
    let handed = Arc::<ScriptedAttempt>::clone(&attempt);
    let error = adapter.run(Box::new(run), handed).await.err().unwrap();
    (error, attempt)
}
fn request_tag(request: &RequestMap) -> String {
    let model = request_text(request, "model").unwrap();
    let raw = request.get("_target_order");
    let order = raw.and_then(integer).unwrap_or(0_i64);
    format!("{model}:{order}")
}
pub(crate) fn request_tags(requests: &[RequestMap]) -> String {
    let tags: Vec<String> = requests.iter().map(request_tag).collect();
    tags.join(",")
}
fn upstream_status(status: u16, body: &'static [u8]) -> GenericError {
    GenericError::from(PassthroughCallError::UpstreamStatus {
        status,
        headers: Vec::new(),
        body: bytes::Bytes::from_static(body),
    })
}
pub(crate) const CHAIN: u8 = 0;
const RETRY_400: u8 = 1;
const EXHAUSTED: u8 = 2;
pub(crate) const ORDERED: u8 = 3;
const TIMEOUT_RETRY: u8 = 4;
const RETRY_STOP: u8 = 5;
const INTERNAL: u8 = 6;
fn retry_stop_error() -> GenericError {
    let mut details = ResponseDetails::<400>::for_provider(String::from("stop"), None, "");
    details.max_retries = Some(11_u32);
    details.num_retries = Some(7_u32);
    let class = ErrorClass::BadRequest(Box::new(details));
    GenericError::from(FailureCause::Class(class))
}
pub(crate) struct ScriptedAttempt(pub(crate) u8, pub(crate) Mutex<Vec<RequestMap>>);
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
            CHAIN if backup => Err(upstream_status(429, b"backup busy")),
            CHAIN if late => Err(upstream_status(503, b"late down")),
            CHAIN => Err(upstream_status(429, b"primary busy")),
            RETRY_400 if count == 1_usize => Err(upstream_status(400, b"bad request")),
            RETRY_400 => Ok(GenericOutcome::Json(text("yes"))),
            EXHAUSTED if backup => Err(upstream_status(503, b"backup down")),
            EXHAUSTED if count == 1_usize => Err(upstream_status(400, b"primary first")),
            EXHAUSTED => Err(upstream_status(429, b"primary latest")),
            ORDERED if ordered_target => Err(upstream_status(503, b"next order down")),
            ORDERED => Err(upstream_status(429, b"preferred order busy")),
            TIMEOUT_RETRY if count == 1_usize => Err(upstream_status(429, b"primary timeout")),
            TIMEOUT_RETRY => pending::<Result<GenericOutcome, GenericError>>().await,
            RETRY_STOP if count > 1_usize => Err(retry_stop_error()),
            INTERNAL if backup => Err(retry_stop_error()),
            RETRY_STOP | INTERNAL => Err(GenericError::from(server_error())),
            other => panic!("unknown scripted mode {other}"),
        }
    }
}
#[tokio::test]
async fn upstream_status_400_retries_to_next_attempt() {
    let adapter = generic_adapter(two_deployments());
    let attempt = Arc::new(ScriptedAttempt(RETRY_400, Mutex::default()));
    let run = Box::new(fallback_run(chat_request("chat"), Json::Null));
    let handed = Arc::<ScriptedAttempt>::clone(&attempt);
    let answer = adapter.run(run, handed).await.unwrap();
    assert_eq!(lock(&attempt.1).len(), 2);
    assert!(matches!(answer, GenericOutcome::Json(body) if body == text("yes")));
}
pub(crate) fn failure_cause(error: GenericError) -> FailureCause {
    let GenericError::Failed(failed) = error else {
        panic!("the walk keeps the generic failure");
    };
    failed.cause
}
pub(crate) fn policy_details(error: GenericError) -> Box<ResponseDetails<400>> {
    let FailureCause::Class(ErrorClass::ContentPolicyViolation(info)) = failure_cause(error) else {
        panic!("the policy error survives the walk");
    };
    info
}
fn server_details(error: GenericError) -> Box<ErrorContext> {
    let FailureCause::Class(ErrorClass::InternalServer(details)) = failure_cause(error) else {
        panic!("the server error survives the walk");
    };
    details
}
fn assert_upstream_failure(error: GenericError, expected_status: u16, expected_body: &[u8]) {
    let FailureCause::Passthrough(PassthroughCallError::UpstreamStatus { status, body, .. }) =
        failure_cause(error)
    else {
        panic!("the upstream status survives the walk");
    };
    assert!(status == expected_status && &*body == expected_body);
}
pub(crate) fn ordered_adapter(max_fallbacks: i64) -> Adapter {
    let entries = vec![
        ordered(entry("chat", "dep-a", "openai/gpt-4o"), 1_u8),
        ordered(entry("chat", "dep-b", "openai/gpt-4o-mini"), 2_u8),
        entry("backup", "dep-c", "openai/gpt-4.1"),
        entry("late", "dep-d", "openai/gpt-4.1-mini"),
    ];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    let mut adapter = generic_adapter(router);
    Arc::get_mut(&mut adapter.config).unwrap().max_fallbacks = max_fallbacks;
    adapter
}
#[tokio::test]
async fn ordered_fallback_walks_preserve_and_restore_upstream_status() {
    let adapter = ordered_adapter(5_i64);
    let run = fallback_run(targeted_request(2_u8), backup_chain());
    let resumed = run.clone();
    let (error, attempt) = scripted(&adapter, EXHAUSTED, run).await;
    assert_upstream_failure(error, 503, b"backup down");
    let handed = Arc::<ScriptedAttempt>::clone(&attempt);
    let failure = failed_walk(&adapter, resumed, handed, server_error()).await;
    assert_upstream_failure(failure, 503, b"backup down");
    ordered_walk_tail(&adapter).await;
}
async fn failed_walk(
    adapter: &Adapter,
    run: Run,
    attempt: Arc<dyn GenericAttempt>,
    raised: ErrorClass,
) -> GenericError {
    let outcome = adapter.walk(Box::new(run), attempt, Some(raised)).await;
    outcome.err().expect("the resumed walk fails")
}
async fn ordered_walk_tail(adapter: &Adapter) {
    for request in [chat_request("chat"), targeted_request(2_u8)] {
        let run = fallback_run(request, Json::Null);
        let (failure, _attempt) = scripted(adapter, ORDERED, run).await;
        assert_upstream_failure(failure, 503, b"next order down");
    }
    ordered_single_tail().await;
    let chain: Json = serde_json::from_str(r#"[{"chat":["backup"]},{"backup":["late"]}]"#).unwrap();
    let (error, attempt) =
        scripted(adapter, CHAIN, fallback_run(chat_request("chat"), chain)).await;
    assert!(request_tags(&lock(&attempt.1)) == ORDERED_TAGS);
    assert_upstream_failure(error, 429, b"backup busy");
    let empty: Json = serde_json::from_str(EMPTY_BACKUP_CHAIN).unwrap();
    let (empty_error, empty_attempt) =
        scripted(adapter, CHAIN, fallback_run(chat_request("chat"), empty)).await;
    assert!(request_tags(&lock(&empty_attempt.1)) == ORDERED_TAGS);
    assert_upstream_failure(empty_error, 503, b"late down");
}
async fn ordered_single_tail() {
    let single = ordered(entry("chat", "dep-a", "openai/gpt-4o"), 1_u8);
    let adapter = generic_adapter(Arc::new(ProxyRouter::build(parts(vec![single])).unwrap()));
    let target: Json = serde_json::from_str(r#"{"model":"chat","_target_order":1}"#).unwrap();
    let run = fallback_run(chat_request("chat"), fallback_chain("chat", vec![target]));
    let (error, attempt) = scripted(&adapter, ORDERED, run).await;
    assert!(request_tags(&lock(&attempt.1)) == "chat:0,chat:0,chat:1,chat:1");
    assert_upstream_failure(error, 429, b"preferred order busy");
}
#[tokio::test]
async fn ordered_max_fallbacks_reaches_second_backup() {
    let adapter = ordered_adapter(1_i64);
    let chain = fallback_chain("chat", vec![text("backup"), text("late")]);
    let (error, attempt) =
        scripted(&adapter, CHAIN, fallback_run(chat_request("chat"), chain)).await;
    assert!(request_tags(&lock(&attempt.1)) == ORDERED_TAGS);
    assert_upstream_failure(error, 503, b"late down");
}
#[tokio::test]
async fn ancestor_internal_error_finalizes_planned_retry_counts() {
    let adapter = generic_adapter(with_backup());
    let run = fallback_run(chat_request("chat"), backup_chain());
    let (error, attempt) = scripted(&adapter, INTERNAL, run).await;
    assert!(request_tags(&lock(&attempt.1)) == "chat:0,chat:0,backup:0");
    let details = server_details(error);
    assert!(details.max_retries == Some(1_u32) && details.num_retries == Some(1_u32));
}
struct CoolingAfter(Arc<AtomicUsize>);
impl RouteServices for CoolingAfter {
    fn cooling_deployments<'read>(&'read self, ids: &'read [String]) -> CoolingFuture<'read> {
        let turn = self.0.fetch_add(1, Ordering::Relaxed);
        let cooled = if turn & 1 == 0 { &[] } else { ids };
        Box::pin(ready(cooled.to_vec()))
    }
}
#[tokio::test]
async fn cooldown_changes_between_reads_keep_primary_without_retry_stamps() {
    let mut adapter = generic_adapter(with_backup());
    let reads = Arc::new(AtomicUsize::new(0));
    Arc::get_mut(&mut adapter.config).unwrap().services =
        Arc::new(CoolingAfter(Arc::clone(&reads)));
    let run = fallback_run(chat_request("chat"), backup_chain());
    let (error, attempt) = scripted(&adapter, INTERNAL, run).await;
    assert_eq!(reads.load(Ordering::Relaxed), 3_usize);
    assert!(request_tags(&lock(&attempt.1)) == "chat:0,chat:0,backup:0");
    let details = server_details(error);
    assert!(details.max_retries.is_none() && details.num_retries.is_none());
}
#[tokio::test]
async fn mock_content_policy_failures_survive_fallback_walks() {
    let ordinary = generic_adapter(with_backup());
    let mut request = chat_request("chat");
    let switch = String::from("mock_testing_content_policy_fallbacks");
    request.insert(switch, Json::Bool(true));
    let ordinary_run = fallback_run(request, backup_chain());
    let (ordinary_error, ordinary_attempt) = scripted(&ordinary, EXHAUSTED, ordinary_run).await;
    assert!(request_tags(&lock(&ordinary_attempt.1)) == "backup:0,backup:0");
    let details = policy_details(ordinary_error);
    assert!(details.message.contains("Context_Policy_Fallbacks=[]"));
    let target: Json = serde_json::from_str(POLICY_TARGET).unwrap();
    let adapter = ordered_adapter(1_i64);
    let target_chain = fallback_chain("chat", vec![target.clone()]);
    let target_run = fallback_run(chat_request("chat"), target_chain);
    let (target_error, target_attempt) = scripted(&adapter, ORDERED, target_run).await;
    assert!(request_tags(&lock(&target_attempt.1)) == "chat:0,chat:0,chat:2,chat:2");
    assert_eq!(policy_details(target_error).status.0, 400_u16);
    let sibling = fallback_chain("chat", vec![text("backup"), target.clone()]);
    let sibling_run = fallback_run(chat_request("chat"), sibling);
    let (sibling_error, sibling_attempt) = scripted(&adapter, ORDERED, sibling_run).await;
    assert!(request_tags(&lock(&sibling_attempt.1)) == SIBLING_MOCK_TAGS);
    assert_eq!(policy_details(sibling_error).status.0, 400_u16);
    let nested_source = r#"[{"chat":["backup"]},{"backup":[{"model":"late","mock_testing_content_policy_fallbacks":true}]}]"#;
    let nested: Json = serde_json::from_str(nested_source).unwrap();
    let nested_run = fallback_run(chat_request("chat"), nested);
    let (nested_error, nested_attempt) = scripted(&ordered_adapter(5_i64), CHAIN, nested_run).await;
    assert!(request_tags(&lock(&nested_attempt.1)) == SIBLING_MOCK_TAGS);
    assert_upstream_failure(nested_error, 429, b"backup busy");
    let mut policy = fallback_run(chat_request("chat"), fallback_chain("chat", vec![target]));
    policy.content_policy_fallbacks = fallback_chain("backup", vec![text("late")]);
    let (policy_error, policy_attempt) = scripted(&ordered_adapter(5_i64), ORDERED, policy).await;
    assert!(request_tags(&lock(&policy_attempt.1)).ends_with("late:0,late:0"));
    assert_eq!(policy_details(policy_error).status.0, 400_u16);
}
#[tokio::test]
async fn resumed_pre_routing_tier_order_survives_backup_failure() {
    let entries = vec![
        entry("front", "dep-front", "openai/gpt-4.1"),
        ordered(entry("tier", "dep-a", "openai/gpt-4o"), 1_u8),
        ordered(entry("tier", "dep-b", "openai/gpt-4o-mini"), 2_u8),
    ];
    let adapter = generic_adapter(Arc::new(ProxyRouter::build(parts(entries)).unwrap()));
    let attempt = Arc::new(ScriptedAttempt(ORDERED, Mutex::default()));
    let mut request = chat_request("front");
    let metadata: Json = serde_json::from_str(r#"{"pre_routing_selected_model":"tier"}"#).unwrap();
    request.insert(String::from("metadata"), metadata);
    let run = fallback_run(request, Json::Null);
    let handed = Arc::<ScriptedAttempt>::clone(&attempt);
    let error = failed_walk(&adapter, run, handed, server_error()).await;
    assert_upstream_failure(error, 503, b"next order down");
    assert!(request_tags(&lock(&attempt.1)) == "tier:2,tier:2");
}
#[tokio::test]
async fn early_stopped_retry_keeps_nonretryable_fields() {
    let mut adapter = generic_adapter(two_deployments());
    Arc::get_mut(&mut adapter.config).unwrap().num_retries = 3_i64;
    let run = fallback_run(chat_request("chat"), Json::Null);
    let (error, attempt) = scripted(&adapter, RETRY_STOP, run).await;
    assert!(lock(&attempt.1).len() == 2_usize);
    let FailureCause::Class(ErrorClass::BadRequest(details)) = failure_cause(error) else {
        panic!("the stopped bad request survives the walk");
    };
    assert!(details.message == "stop");
    assert!(details.max_retries == Some(11_u32) && details.num_retries == Some(7_u32));
}
#[tokio::test]
async fn ordinary_fallback_walks_restore_primary_upstream_status() {
    let adapter = generic_adapter(with_backup());
    let first_run = fallback_run(chat_request("chat"), backup_chain());
    let (first_error, first_attempt) = scripted(&adapter, EXHAUSTED, first_run).await;
    assert!(request_tags(&lock(&first_attempt.1)) == "chat:0,chat:0,backup:0,backup:0");
    assert_upstream_failure(first_error, 429, b"primary latest");
    let entries = vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        ordered(entry("backup", "dep-c", "openai/gpt-4.1"), 1_u8),
        ordered(entry("backup", "dep-d", "openai/gpt-4.1-mini"), 2_u8),
    ];
    let nested = generic_adapter(Arc::new(ProxyRouter::build(parts(entries)).unwrap()));
    let nested_run = fallback_run(chat_request("chat"), backup_chain());
    let (nested_error, nested_attempt) = scripted(&nested, EXHAUSTED, nested_run).await;
    assert!(lock(&nested_attempt.1).iter().any(|request| {
        request.get("model") == Some(&text("backup")) && request.contains_key("_target_order")
    }));
    assert_upstream_failure(nested_error, 429, b"primary latest");
}
#[rstest]
#[case::backup_fails((false, None))]
#[case::before_attempt((true, None))]
#[case::stamped_backup((false, Some(0_u8)))]
#[case::resumed_backup((false, Some(1_u8)))]
#[tokio::test]
async fn resumed_content_policy_survives_successor_failures(#[case] setup: (bool, Option<u8>)) {
    let adapter = ordered_adapter(5_i64);
    let attempt = Arc::new(ScriptedAttempt(CHAIN, Mutex::default()));
    let (prepare_fails, depth) = setup;
    let mut request = chat_request("chat");
    if prepare_fails {
        request.insert(String::from("metadata"), text("bad"));
    }
    if let Some(level) = depth {
        request.insert(ATTEMPTED_TARGETS.to_owned(), Json::List(vec![text("chat")]));
        request.insert(String::from("fallback_depth"), json_number(level));
        request.insert(String::from("max_fallbacks"), json_number(5_u8));
    }
    let raised = ResponseDetails::<400>::for_provider(String::from("policy blocked"), None, "");
    let policy = ErrorClass::ContentPolicyViolation(Box::new(raised));
    let run = fallback_run(request, backup_chain());
    let handed = Arc::<ScriptedAttempt>::clone(&attempt);
    let error = failed_walk(&adapter, run, handed, policy).await;
    let seen = lock(&attempt.1);
    assert!(seen.len() == if prepare_fails { 0_usize } else { 2_usize });
    let backup = text("backup");
    assert!(seen.iter().all(|row| row.get("model") == Some(&backup)));
    let details = policy_details(error);
    assert!(details.message == "policy blocked" && details.status.0 == 400_u16);
}
#[tokio::test]
async fn retry_timeout_supersedes_a_primary_upstream_failure() {
    let mut adapter = generic_adapter(two_deployments());
    Arc::get_mut(&mut adapter.config).unwrap().timeouts.timeout = TimeoutSeconds(0.5_f64);
    let run = fallback_run(chat_request("chat"), Json::Null);
    let (error, attempt) = scripted(&adapter, TIMEOUT_RETRY, run).await;
    assert_eq!(lock(&attempt.1).len(), 2);
    let FailureCause::Class(ErrorClass::Timeout(details)) = failure_cause(error) else {
        panic!("the retry deadline is the terminal failure");
    };
    assert_eq!(details.original_status.0, 408_u16);
}
const FILTER_METADATA: &str = r#"{"_routing_plugin_candidate_models":["openai/gpt-4o-mini"]}"#;
const POLICY_TARGET: &str = r#"{"model":"backup","mock_testing_fallbacks":false,"mock_testing_content_policy_fallbacks":true}"#;
const EMPTY_BACKUP_CHAIN: &str = r#"[{"chat":["backup","late"]},{"backup":[]}]"#;
const SIBLING_MOCK_TAGS: &str = "chat:0,chat:0,chat:2,chat:2,backup:0,backup:0";
#[tokio::test]
async fn routing_plugins_filter_and_refuse_blocking_selection() {
    let base = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    let messages = base.get("messages").cloned().unwrap();
    let mut filtering = base.clone();
    let metadata: Json = serde_json::from_str(FILTER_METADATA).unwrap();
    filtering.insert(String::from("metadata"), metadata);
    let with_plugins = routed(two_deployments(), Candidates);
    assert!(picked_id(&with_plugins, &messages, &filtering).await == text("dep-b"));
    let mut router = two_deployments();
    let plugin = Arc::new(CountingPlugin(AtomicUsize::new(0)));
    let held = Arc::get_mut(&mut router).unwrap();
    let plugins = &mut held.routing_plugins;
    plugins.push(Arc::<CountingPlugin>::clone(&plugin));
    let mut routing = routed(router, Services);
    let selection = Selection("chat", &messages, None, &base, None, None);
    let error = routing.select_sync(&selection).await.unwrap_err();
    assert!(error.to_string().contains("routing-plugin pipeline"));
    Arc::get_mut(&mut routing.config).unwrap().strategy = RoutingStrategy::UsageBasedRouting;
    let legacy = routing.select(&selection).await.unwrap_err();
    assert!(legacy.to_string().contains("routing-plugin pipeline"));
    assert_eq!(plugin.0.load(Ordering::Relaxed), 0_usize);
}
struct WiredSync(ModelGeneralizations, RoutingGroup, Arc<LeastBusy>);
impl RouteServices for WiredSync {
    fn min_cooldown(&self, _model_ids: &[String]) -> f64 {
        9.5_f64
    }
    fn cooldown_list(&self) -> Vec<String> {
        vec![String::from("dep-a")]
    }
    fn cooling_deployments<'read>(&'read self, _: &'read [String]) -> CoolingFuture<'read> {
        Box::pin(ready(vec![String::from("cooled")]))
    }
    fn health_inputs(&self) -> HealthInputsFuture<'_> {
        let mut inputs = HealthInputs::NONE;
        inputs.enabled = true;
        Box::pin(ready(inputs))
    }
    fn model_generalizations(&self) -> Option<&ModelGeneralizations> {
        Some(&self.0)
    }
    fn routing_group(&self, _model: &str) -> Option<&RoutingGroup> {
        Some(&self.1)
    }
    fn rpm_counts(&self, _model_id: &str, _group: &str) -> RpmUsage {
        RpmUsage::Skipped
    }
    fn least_busy(&self) -> Option<Arc<LeastBusy>> {
        Some(Arc::clone(&self.2))
    }
}
#[tokio::test]
async fn synchronous_services_delegate_blocking_reads() {
    let tier = RoutingGroup::new(String::from("g"), Vec::new(), "lar1", None, None).unwrap();
    let counters = Arc::new(LeastBusy {
        local: local_store(&local_ttl_cache::Settings::default(), Arc::new(|| 0.0_f64)).unwrap(),
        shared: None,
    });
    let supplied = Arc::new(WiredSync(ModelGeneralizations::default(), tier, counters));
    let svc = SyncRouteServices(Arc::<WiredSync>::clone(&supplied));
    assert_eq!(svc.min_cooldown(&[]).to_bits(), 9.5_f64.to_bits());
    assert_eq!(svc.cooldown_list(), vec![String::from("dep-a")]);
    assert_eq!(svc.cooling_deployments(&[]).await.len(), 1_usize);
    assert!(svc.health_inputs().await.enabled && svc.rpm_counts("dep-a", "g") == RpmUsage::Skipped);
    let general = svc.model_generalizations().unwrap();
    assert!(addr_eq(general, supplied.model_generalizations().unwrap()));
    let group = svc.routing_group("g").unwrap();
    assert!(addr_eq(group, supplied.routing_group("g").unwrap()));
    let busy = svc.least_busy().unwrap();
    assert!(Arc::ptr_eq(&busy, &supplied.least_busy().unwrap()));
}
#[rstest]
#[case::missing_role(r#"[{"content":"hi"}]"#, 0_usize, "missing field `role`")]
#[case::content_type(r#"[{"role":"user","content":17}]"#, 0_usize, UNTAGGED_CONTENT)]
#[case::untyped(r#"[{"role":"user","content":[{}]}]"#, 0_usize, UNTAGGED_CONTENT)]
#[case::only_non_objects("[7,8]", 0_usize, EXPECTED_MESSAGE)]
#[case::second(r#"[{"role":"user","content":"hi"},7]"#, 1_usize, EXPECTED_MESSAGE)]
#[tokio::test]
async fn invalid_messages(#[case] source: &str, #[case] index: usize, #[case] reason: &str) {
    let messages: Json = serde_json::from_str(source).unwrap();
    let routing = adapter(two_deployments());
    let request = weighted_request("chat", None);
    let selection = Selection("chat", &messages, None, &request, None, None);
    let shown = routing.select(&selection).await.unwrap_err().to_string();
    assert!(shown.contains("request field messages"), "{shown}");
    assert!(shown.contains(format!("index {index}").as_str()), "{shown}");
    assert!(shown.contains(reason), "{shown}");
}
#[tokio::test]
async fn policy_mock_survives_ordinary_sibling_and_failing_policy_successor() {
    let adapter = ordered_adapter(5_i64);
    let source = r#"[{"chat":["backup",{"model":"backup","mock_testing_content_policy_fallbacks":true}]},{"backup":[]}]"#;
    let mut run = fallback_run(chat_request("chat"), serde_json::from_str(source).unwrap());
    run.content_policy_fallbacks = fallback_chain("backup", vec![text("late")]);
    let (error, attempt) = scripted(&adapter, CHAIN, run).await;
    assert!(request_tags(&lock(&attempt.1)) == ORDERED_TAGS);
    assert_eq!(policy_details(error).status.0, 400_u16);
}
