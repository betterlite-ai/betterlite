use crate::cost_estimate_route::deployments::routing_groups;
use crate::messages_call::outcome::MessagesDispatch;
use crate::routing::access_windows::deployment_windows;
use crate::routing::retry_policy::{RetrySettings, resolve as resolve_retry};
use crate::state::ServerState;
use betterlite_auth::auth_model_lists::providers::is_declared_provider;
use betterlite_config::sections::{
    deployment_request_params::DeploymentRequestParams,
    fallback_plans::Settings as FallbackSettings, settings::JsonValue,
};
use betterlite_models::{
    catalog::ModelCatalog,
    decisions::Json,
    json_provider_registry::JSONProviderRegistry,
    provider_defaults_a::policies::ProviderPolicies,
    provider_defaults_b::globals::GlobalCredentials,
    resolution::{ResolutionContext, inferred::inferred_provider},
};
use betterlite_openai::{
    chat::{deployment::ChatDeployment, execution::ChatExecutor},
    openai_base_config::Object as JsonMap,
};
use betterlite_router::{
    access_windows::window::ModelAccessWindow,
    routing_groups::index::RoutingGroupIndex,
    wildcard_catalog::{Candidate, PatternCatalog},
};
use jiff::tz::TimeZoneDatabase;
use secrecy::ExposeSecret as _;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
mod attempt;
mod resolve;
pub(super) struct SkillsRouting {
    pub(super) executor: Arc<ChatExecutor>,
    pub(super) dispatch: Arc<dyn MessagesDispatch>,
    pub(super) model_names: BTreeSet<String>,
    aliases: BTreeMap<String, String>,
    pub(super) patterns: PatternCatalog,
    pub(super) groups: RoutingGroupIndex,
    windows: Vec<Option<Vec<ModelAccessWindow>>>,
    pub(super) declared: Vec<Option<String>>,
    pub(super) retry: RetrySettings,
    pub(super) fallbacks: FallbackSettings,
    pub(super) deployment_retries: Vec<Option<u32>>,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) registry: JSONProviderRegistry,
}
impl SkillsRouting {
    pub(super) fn new(state: &ServerState, dispatch: Arc<dyn MessagesDispatch>) -> Arc<Self> {
        let executor = Arc::clone(&state.executor);
        let registry = JSONProviderRegistry::load();
        let names = model_names(&executor);
        let retry_section = &state.config.sections.retry_policy;
        Arc::new(Self {
            dispatch,
            groups: routing_group_index(state, &names),
            model_names: names,
            aliases: aliases(state),
            patterns: patterns(&executor),
            windows: access_windows(state),
            declared: state
                .config
                .sections
                .provider_resolution
                .deployments
                .clone(),
            retry: resolve_retry(retry_section),
            fallbacks: state.config.sections.fallback_plans.clone(),
            deployment_retries: retry_section.deployment_num_retries.clone(),
            environment: state.shared.environment.clone(),
            registry,
            executor,
        })
    }
    pub(super) fn serves(&self, model: &str) -> bool {
        self.model_names.contains(model)
            || self.deployment_id(model).is_some()
            || self.aliases.contains_key(model)
            || self.groups.callable_group(model).is_some()
            || self.patterns.route(model, None).is_some()
    }
}
fn model_names(executor: &ChatExecutor) -> BTreeSet<String> {
    let deployments = &executor.deployments;
    deployments
        .iter()
        .map(|item| item.model_group.clone())
        .collect()
}
fn aliases(state: &ServerState) -> BTreeMap<String, String> {
    let entries = &state.config.sections.deployment_catalog.model_group_alias;
    entries
        .iter()
        .map(|(name, entry)| (name.clone(), entry.model.clone()))
        .collect()
}
fn patterns(executor: &ChatExecutor) -> PatternCatalog {
    let mut catalog = PatternCatalog::default();
    for deployment in &executor.deployments {
        if !deployment.model_group.contains('*') {
            continue;
        }
        let candidate = Candidate {
            model_id: Some(deployment.model_id.clone()),
            model: deployment.litellm_model.clone(),
        };
        if let Err(error) = catalog.add_pattern(&deployment.model_group, candidate) {
            let group = &deployment.model_group;
            tracing::warn!(%error, model_group = %group, "ignoring an advisor wildcard pattern");
        }
    }
    catalog
}
fn routing_group_index(state: &ServerState, names: &BTreeSet<String>) -> RoutingGroupIndex {
    routing_groups(&state.config, names).unwrap_or_else(|error| {
        tracing::warn!(%error, "ignoring advisor routing groups that do not build");
        RoutingGroupIndex::default()
    })
}
fn access_windows(state: &ServerState) -> Vec<Option<Vec<ModelAccessWindow>>> {
    let database = TimeZoneDatabase::from_env();
    let section = &state.config.sections.access_windows;
    deployment_windows(section, &database).unwrap_or_else(|error| {
        tracing::warn!(%error, "ignoring advisor access windows that do not build");
        Vec::new()
    })
}
fn provider_for(
    declared: Option<&str>,
    model: &str,
    catalog: &ModelCatalog,
    environment: &BTreeMap<String, String>,
    registry: &JSONProviderRegistry,
) -> Option<String> {
    if let Some(provider) = declared.filter(|value| !value.is_empty()) {
        return Some(provider.to_owned());
    }
    if model.is_empty() {
        return None;
    }
    if let Some((prefix, _)) = model.split_once('/')
        && is_declared_provider(prefix)
    {
        return Some(prefix.to_owned());
    }
    let empty = BTreeSet::new();
    let context = ResolutionContext {
        catalog,
        known_model_names: &empty,
        custom_providers: &empty,
        environment,
        registry: registry.clone(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    inferred_provider(model, &context).map(|identity| identity.slug().to_owned())
}
pub(super) fn write_deployment(
    data: &mut JsonMap,
    deployment: &ChatDeployment,
    model: &str,
    provider: Option<&str>,
) {
    data.insert(String::from("model"), JsonValue::String(model.to_owned()));
    if let Some(provider) = provider {
        let name = JsonValue::String(provider.to_owned());
        data.insert(String::from("custom_llm_provider"), name);
    }
    if !deployment.api_base.is_empty() {
        let base = JsonValue::String(deployment.api_base.clone());
        put(data, "api_base", Some(base));
    }
    if let Some(api_key) = &deployment.api_key {
        let secret = JsonValue::String(api_key.expose_secret().to_owned());
        put(data, "api_key", Some(secret));
    }
    write_timeout(data, deployment.timeout_seconds);
    write_params(data, &deployment.request_params);
    write_model_info(data, &deployment.model_id);
}
fn put(data: &mut JsonMap, key: &str, candidate: Option<JsonValue>) {
    let Some(present) = candidate else { return };
    if data.get(key).is_none_or(JsonValue::is_null) {
        data.insert(key.to_owned(), present);
    }
}
fn write_timeout(data: &mut JsonMap, seconds: f64) {
    if data.get("timeout").is_some_and(|value| !value.is_null()) {
        return;
    }
    let existing = data.get("request_timeout").filter(|value| !value.is_null());
    let timeout = existing
        .cloned()
        .unwrap_or_else(|| JsonValue::from(seconds));
    data.insert(String::from("timeout"), timeout);
}
fn encode_optional<T: Serialize>(field: Option<&T>) -> Option<JsonValue> {
    field.map(|inner| serde_json::to_value(inner).unwrap_or(JsonValue::Null))
}
macro_rules! forward {
    ($data:expr, $params:expr, $($key:literal => $field:ident),* $(,)?) => {
        $(put($data, $key, encode_optional($params.$field.as_ref()));)*
    };
}
fn write_params(data: &mut JsonMap, params: &DeploymentRequestParams) {
    forward!(data, params,
        "reasoning_effort" => reasoning_effort, "user" => user, "service_tier" => service_tier, "prompt_cache_key" => prompt_cache_key, "prompt_cache_retention" => prompt_cache_retention, "safety_identifier" => safety_identifier, "verbosity" => verbosity, "temperature" => temperature, "top_p" => top_p, "presence_penalty" => presence_penalty, "frequency_penalty" => frequency_penalty,
        "n" => choice_count, "max_tokens" => max_tokens, "max_completion_tokens" => max_completion_tokens, "seed" => seed, "top_logprobs" => top_logprobs, "parallel_tool_calls" => parallel_tool_calls, "logprobs" => logprobs, "store" => store, "modalities" => modalities, "stop" => stop, "logit_bias" => logit_bias, "response_format" => response_format, "prediction" => prediction, "audio" => audio, "functions" => functions, "function_call" => function_call, "thinking" => thinking, "web_search_options" => web_search_options, "metadata" => metadata, "reasoning" => reasoning, "output_config" => output_config, "extra_body" => extra_body, "tool_choice" => tool_choice,
    );
    merge_tools(data, params);
}
fn merge_tools(data: &mut JsonMap, params: &DeploymentRequestParams) {
    let mut merged = Vec::new();
    if let Some(Json::List(items)) = params.tools.as_ref() {
        merged.extend(items.iter().map(wire));
    }
    if let Some(JsonValue::Array(items)) = data.get("tools") {
        merged.extend(items.iter().cloned());
    }
    if !merged.is_empty() {
        data.insert(String::from("tools"), JsonValue::Array(merged));
    }
}
fn wire(value: &Json) -> JsonValue {
    serde_json::to_value(value).unwrap_or(JsonValue::Null)
}
fn write_model_info(data: &mut JsonMap, model_id: &str) {
    let slot = data
        .entry("litellm_metadata".to_owned())
        .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    if !slot.is_object() {
        *slot = JsonValue::Object(JsonMap::new());
    }
    let JsonValue::Object(metadata) = slot else {
        return;
    };
    let info_slot = metadata
        .entry("model_info".to_owned())
        .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    if !info_slot.is_object() {
        *info_slot = JsonValue::Object(JsonMap::new());
    }
    let JsonValue::Object(info) = info_slot else {
        return;
    };
    info.insert("id".to_owned(), JsonValue::String(model_id.to_owned()));
}
