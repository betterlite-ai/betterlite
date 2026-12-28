pub mod attempts;
pub mod generic_attempts;
pub mod reads;
pub mod scheduler;

mod tests;

use betterlite_anthropic::usage::{ReasoningTokenCounter, calculate_usage};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_stream_primitives::decode::JsonShape;
use betterlite_core::api::responses_stream_primitives::error_fields::{
    StreamErrorAttributes, StreamErrorObject, error_status_and_message,
};
use betterlite_core::api::responses_stream_primitives::failure::map_stream_error_to_exception;
use betterlite_core::stream_log_assembly::responses::logging_usage;
use betterlite_error::error::ErrorClass;
use betterlite_logging::fields::usage::{ResponseUsage, get_usage_from_response_obj};
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::router_predicates::params::{ParamSupport as _, ResolvedProvider};
use betterlite_router::routing_state::metadata::COUNTED_TOKENS_KEY;
use betterlite_sdk::call_setup::RequestMap;
use std::convert::Infallible;

use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_router::cooldown_decisions::config::{
    CooldownDecisionError, cooldown_policy, cooldown_settings,
};
use betterlite_router::cooldown_policy::counter::AllowedFailsStore;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::cooldown_state::cooldown::CooldownCache;
use betterlite_router::cooldown_state::store::StoreCooldowns;
use betterlite_router::routing_state::Settings as CounterSettings;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::{Clock, RoutingValueStore, StoreError, local_store};
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_call_types::ports::Executor;

use self::attempts::{Attempt, AttemptLeg, Callbacks};
use self::generic_attempts::{ExecutorCallbacks, provider_class};
use crate::proxy_router::pre_call_inputs::RouterParams;
use crate::router_source::RouterSource;
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;

#[derive(Debug, thiserror::Error)]
pub enum RouterCachesError {
    #[error("the local routing store could not be built: {0}")]
    Store(#[from] StoreError),
    #[error("the cooldown policy could not be built: {0}")]
    Policy(#[from] CooldownDecisionError),
}

// Router.cache, the dual cache over the router's Redis or memory alone, with the counters and the cooldown service over it
#[derive(Clone)]
pub struct RouterCaches {
    pub local: Arc<RoutingValueStore>,
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    pub cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
}

impl RouterCaches {
    pub fn new(
        config: &Config,
        remote: Option<Arc<RoutingStateStore>>,
        clock: Clock,
    ) -> Result<Self, RouterCachesError> {
        let sections = &config.sections;
        let local = Arc::new(local_store(&sections.local_ttl_cache, Arc::clone(&clock))?);
        let counters = Arc::new(RouterCounters::new(
            CounterSettings {
                sync_interval: None,
                default_sync_interval: sections.routing_state.default_sync_interval,
                should_batch_redis_writes: remote.is_some(),
            },
            Arc::clone(&local),
            remote.clone(),
        ));
        let policy = cooldown_policy(&sections.cooldown_decisions)?;
        let settings = cooldown_settings(&sections.cooldown_state, policy.cooldown_time.0);
        let stores = Arc::new(StoreCooldowns {
            store: remote.clone(),
        });
        let cache = CooldownCache::new(&settings, stores, clock);
        let cooldowns = Arc::new(CooldownPolicyService::new(
            policy,
            cache,
            Arc::clone(&counters),
            AllowedFailsStore {
                local: Arc::clone(&local),
                remote,
            },
            Vec::new(),
        ));
        Ok(Self {
            local,
            counters,
            cooldowns,
        })
    }
}

impl ExecutorCallbacks {
    #[must_use]
    pub fn wrap(
        entries: &[(String, Executor)],
        source: &Arc<dyn RouterSource>,
        caches: &RouterCaches,
        clock: &Arc<dyn WrapperClock>,
        leg: fn(&str) -> AttemptLeg,
    ) -> Vec<(String, Executor)> {
        entries
            .iter()
            .map(|(name, inner)| {
                let outer: Executor = Arc::new(Self {
                    inner: Arc::clone(inner),
                    source: Arc::clone(source),
                    cooldowns: Arc::clone(&caches.cooldowns),
                    counters: Arc::clone(&caches.counters),
                    clock: Arc::clone(clock),
                    leg: leg(name),
                });
                (name.clone(), outer)
            })
            .collect()
    }
}

fn total_tokens(body: &Json) -> i64 {
    if object_field(body, "kind").and_then(JsonShape::optional_str) == Some("chunks")
        && let Some(Json::List(chunks)) = object_field(body, "chunks")
    {
        // TextAnswer::Chunks holds serialized chunks and the last usage is cumulative.
        for chunk in chunks.iter().rev() {
            if let Json::Text(text) = chunk
                && text.len() <= ApiLimits::default().max_json_bytes
                && let Ok(decoded) = serde_json::from_str::<Json>(text)
                && let Some(fields) = usage_fields(&decoded)
            {
                return usage_tokens(Some(fields));
            }
        }
        return 0;
    }
    // RagCompletion collects all chunks. Each usage report is cumulative, including the last one.
    let fields = if let Json::List(chunks) = body {
        chunks.iter().rev().find_map(usage_fields)
    } else {
        usage_fields(body)
    };
    usage_tokens(fields)
}

fn usage_tokens(fields: Option<&RequestMap>) -> i64 {
    let usage = fields.map_or(ResponseUsage::Absent, |mapping| {
        ResponseUsage::Mapping(mapping.clone())
    });
    match get_usage_from_response_obj(usage, None, &logging_usage) {
        Ok(counts) => counts.total_tokens,
        Err(error) => {
            tracing::debug!(%error, "the deployment answer carried invalid usage");
            0
        }
    }
}

fn usage_fields(body: &Json) -> Option<&RequestMap> {
    let response = object_field(body, "response").unwrap_or(body);
    let Some(Json::Object(fields)) = object_field(response, "usage") else {
        return None;
    };
    Some(fields)
}

// Messages supply token counts directly and have no reasoning text to tokenize here.
struct ReportedUsage;
impl ReasoningTokenCounter for ReportedUsage {
    type Failure = Infallible;
    fn count_reasoning_tokens(&self, _text: &str) -> Result<usize, Infallible> {
        Ok(0)
    }
}

fn message_tokens(fields: RequestMap) -> i64 {
    if !fields.contains_key("input_tokens") && !fields.contains_key("iterations") {
        return usage_tokens(Some(&fields));
    }
    match calculate_usage(&Json::Object(fields), None, None, None, &ReportedUsage) {
        Ok(usage) => usage.total_tokens,
        Err(error) => {
            tracing::debug!(%error, "invalid Messages usage");
            0
        }
    }
}

const METADATA_FIELDS: &[&str] = &[
    "model_group",
    "deployment",
    "internal_call_origin",
    COUNTED_TOKENS_KEY,
];

fn callback_params(request: &RequestMap) -> RequestMap {
    let mut params = RequestMap::new();
    for key in ["model_info", "metadata", "litellm_metadata"] {
        let Some(Json::Object(fields)) = request.get(key) else {
            continue;
        };
        let names: &[&str] = if key == "model_info" {
            &["id"]
        } else {
            METADATA_FIELDS
        };
        let mut facts = RequestMap::new();
        for &name in names {
            let Some(value) = fields.get(name) else {
                continue;
            };
            let kept = match value {
                Json::Text(text) if text.len() <= ApiLimits::default().max_json_bytes => {
                    value.clone()
                }
                Json::Number(count) if count.as_i64().is_some() => value.clone(),
                Json::Null
                | Json::Text(_)
                | Json::Bool(_)
                | Json::Number(_)
                | Json::List(_)
                | Json::Object(_) => Json::Null,
            };
            facts.insert(name.to_owned(), kept);
        }
        params.insert(key.to_owned(), Json::Object(facts));
    }
    for key in ["timeout", "client_side_timeout"] {
        if let Some(value @ (Json::Bool(_) | Json::Number(_))) = request.get(key) {
            params.insert(key.to_owned(), value.clone());
        }
    }
    params
}

fn response_terminal(event: &Json, attempt: &Attempt) -> Result<bool, ErrorClass> {
    let payload = match object_field(event, "type").and_then(JsonShape::optional_str) {
        Some("response.completed" | "response.incomplete") => return Ok(true),
        Some("response.failed") => object_field(event, "response").unwrap_or(event),
        Some("error") => event,
        _ => return Ok(false),
    };
    let error = object_field(payload, "error").unwrap_or(payload);
    let object = if let Json::Object(fields) = error {
        StreamErrorObject::Mapping(fields)
    } else {
        StreamErrorObject::Attributes(StreamErrorAttributes::default())
    };
    if let Some(target) = &attempt.provider
        && let Ok(redactor) = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
    {
        return Err(map_stream_error_to_exception(
            object,
            &target.model,
            &target.custom_llm_provider,
            &redactor,
        ));
    }
    let (status, message) = error_status_and_message(object);
    Err(provider_class(Some(status), &message))
}

impl<T: ?Sized> Callbacks<T> {
    fn response_provider(&self, name: &str, request: &RequestMap) -> Option<ResolvedProvider> {
        if !matches!(name, "responses" | "aresponses") {
            return None;
        }
        let model = request.get("model")?.optional_str()?;
        let provider = request
            .get("custom_llm_provider")
            .and_then(JsonShape::optional_str);
        RouterParams {
            source: Arc::clone(&self.source),
        }
        .resolve_provider(model, provider)
    }

    #[must_use]
    pub fn observe_passthrough(&self, params: &RequestMap, result: SuccessResult) -> SuccessResult {
        if matches!(result, SuccessResult::Other(Json::Null)) {
            return result;
        }
        let attempt = self.begin(ALLM_PASSTHROUGH_ROUTE, params).stamped();
        attempt.success(total_tokens(result.response()));
        result
    }
}
