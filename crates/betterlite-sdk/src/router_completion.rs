pub mod ports;
pub mod types;

mod acompletion;
mod batch;
mod completion;
mod mirror;
mod stream_fallback;
mod support;
mod usage;

mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::call_setup::RequestMap;
use crate::call_wrapper::ports::WrapperClock;
use crate::call_wrapper::target::CallTarget;
use crate::silent_experiment::SilentExperiments;

use self::ports::{
    Compaction, DeploymentClients, ErrorStamps, FallbackRuns, PromptManagement, ReasoningSteps,
    RouterMetrics, Routing, Schedulers, StreamWrappers,
};
use self::support::chain;
use self::types::{CallCounts, FallbackRun, RouterError, SyncBridge};

pub(crate) const ORIGINAL_FUNCTION: &str = "original_function";
pub(crate) const SILENT_MODEL: &str = "silent_model";
pub(crate) const INCLUDE_FALLBACK_ERRORS: &str = "include_fallback_errors";
pub(crate) const ASYNC_ATTEMPT: &str = "_acompletion";
pub(crate) const SYNC_ATTEMPT: &str = "_completion";
pub(crate) const CHAT_SURFACE: &str = "chat";
pub(crate) const CONTENT_BLOCKED: &str = "Response output was blocked.";

// The services a router call reaches, each one a port because betterlite-sdk cannot depend on betterlite-router.
pub struct RouterCompletionParts {
    pub routing: Arc<dyn Routing>,
    pub stamps: Arc<dyn ErrorStamps>,
    pub fallbacks: Arc<dyn FallbackRuns>,
    pub streams: Arc<dyn StreamWrappers>,
    pub reasoning: Arc<dyn ReasoningSteps>,
    pub compaction: Arc<dyn Compaction>,
    pub scheduler: Arc<dyn Schedulers>,
    pub metrics: Arc<dyn RouterMetrics>,
    pub clients: Arc<dyn DeploymentClients>,
    pub prompts: Arc<dyn PromptManagement>,
    pub silent: SilentExperiments,
    pub clock: Arc<dyn WrapperClock>,
    pub bridge: Arc<dyn SyncBridge>,
    pub async_target: Arc<dyn CallTarget>,
    pub sync_target: Arc<dyn CallTarget>,
}

// The router_settings keys a completion call reads, with LiteLLM's defaults.
pub struct RouterSettings {
    pub cache_responses: bool,
    pub default_priority: Option<i64>,
    pub default_litellm_params: JsonObject,
    pub fallbacks: Json,
    pub context_window_fallbacks: Json,
    pub content_policy_fallbacks: Json,
    pub expose_router_debug_in_errors: bool,
}

impl Default for RouterSettings {
    fn default() -> Self {
        Self {
            cache_responses: false,
            default_priority: None,
            default_litellm_params: JsonObject::new(),
            fallbacks: Json::Null,
            context_window_fallbacks: Json::Null,
            content_policy_fallbacks: Json::Null,
            expose_router_debug_in_errors: false,
        }
    }
}

// Router.acompletion and Router.completion joined to the services above; built once, cloned per stream.
#[derive(Clone)]
pub struct RouterCompletion {
    pub parts: Arc<RouterCompletionParts>,
    pub settings: Arc<RouterSettings>,
    pub counters: Arc<Mutex<BTreeMap<String, CallCounts>>>,
}

#[derive(Clone, Copy)]
pub(crate) enum CountKind {
    Total,
    Success,
    Fail,
}

impl RouterCompletion {
    pub(crate) fn record_count(&self, model: &str, kind: CountKind) {
        let mut counts = self.counters.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = counts.entry(model.to_owned()).or_default();
        let counter = match kind {
            CountKind::Total => &mut entry.total,
            CountKind::Success => &mut entry.success,
            CountKind::Fail => &mut entry.fail,
        };
        *counter = counter.saturating_add(1);
    }

    // initial_kwargs.get(key, self.key): a request may carry its own chain, and an explicit null is one.
    pub(crate) fn fallback_run(&self, request: RequestMap) -> FallbackRun {
        let settings = self.settings.as_ref();
        let window = &settings.context_window_fallbacks;
        let policy = &settings.content_policy_fallbacks;
        FallbackRun {
            fallbacks: chain(&request, "fallbacks", &settings.fallbacks),
            context_window_fallbacks: chain(&request, "context_window_fallbacks", window),
            content_policy_fallbacks: chain(&request, "content_policy_fallbacks", policy),
            include_fallback_errors: matches!(
                request.get(INCLUDE_FALLBACK_ERRORS),
                Some(Json::Bool(true))
            ),
            request,
        }
    }

    // ast-grep-ignore: no-long-names
    pub fn update_kwargs_with_default_litellm_params(
        &self,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        // Router._update_kwargs_with_default_litellm_params: request values win.
        let mut defaults = self.settings.default_litellm_params.clone();
        let metadata_defaults = match defaults.shift_remove("metadata") {
            None | Some(Json::Null) => JsonObject::new(),
            Some(Json::Object(fields)) => fields,
            Some(_) => return Err(RouterError::from("the metadata default must be an object")),
        };
        for (name, value) in defaults {
            if !matches!(value, Json::Null) {
                request.entry(name).or_insert(value);
            }
        }
        merge_metadata(request, metadata_key, metadata_defaults)
    }
}

// kwargs.setdefault(name, {}).update(metadata_defaults): the defaults win over the request's own metadata keys.
fn merge_metadata(
    request: &mut RequestMap,
    metadata_key: &str,
    defaults: JsonObject,
) -> Result<(), RouterError> {
    let bucket = request
        .entry(metadata_key.to_owned())
        .or_insert_with(|| Json::Object(JsonObject::new()));
    if matches!(bucket, Json::Null) {
        *bucket = Json::Object(JsonObject::new());
    }
    let Json::Object(fields) = bucket else {
        return Err(RouterError::from(format!(
            "the {metadata_key} value must be an object"
        )));
    };
    for (name, value) in defaults {
        fields.insert(name, value);
    }
    Ok(())
}
