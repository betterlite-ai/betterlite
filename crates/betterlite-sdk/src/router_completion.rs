pub mod ports;
pub mod types;

mod acompletion;
mod answer_metadata;
mod batch;
mod completion;
mod mirror;
mod prompt_calls;
mod stream_fallback;
pub(crate) mod support;

pub(crate) mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use futures_util::StreamExt as _;
use futures_util::future::join_all;
use futures_util::stream::FuturesUnordered;

use crate::call_setup::RequestMap;
use crate::call_wrapper::metadata::ResponseMetadataUpdater;
use crate::call_wrapper::ports::WrapperClock;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::silent_experiment::SilentExperiments;

use self::acompletion::{QueuedCompletion, attempt_error, begin_attempt, complete_attempt};
use self::batch::stamp_fastest;
use self::completion::run_sync_fallbacks;
use self::ports::{
    ApiBaseLookup, CallCompaction, Compaction, DeploymentClients, ErrorStamps, FallbackRuns,
    FallbackStreamHelpers, PromptManagement, ReasoningSteps, RouterMetrics, Routing, Schedulers,
    StreamWrappers,
};
use self::support::{chain, merge_metadata, prepare_call, stream_flag, text_field};
use self::types::{
    AsyncAnswer, AttemptScope, CallCounts, FallbackRun, PromptCalls, RouterError, RouterService,
    SyncAnswer, SyncBridge,
};

pub(crate) const ORIGINAL_FUNCTION: &str = "original_function";
pub(crate) const SILENT_MODEL: &str = "silent_model";
pub(crate) const INCLUDE_FALLBACK_ERRORS: &str = "include_fallback_errors";
// LiteLLM's attempted_targets kwarg: the fallback walk stamps it on each hop, and no provider call receives it
pub const ATTEMPTED_TARGETS: &str = "__b8630_attempted_targets";
pub(crate) const ASYNC_ATTEMPT: &str = "_acompletion";
pub(crate) const SYNC_ATTEMPT: &str = "_completion";
pub(crate) const CHAT_SURFACE: &str = "chat";
pub(crate) const CONTENT_BLOCKED: &str = "Response output was blocked.";

// The services a router call reaches, each one a port because betterlite-sdk cannot depend on betterlite-router.
pub struct RouterCompletionParts {
    pub api_base: Arc<dyn ApiBaseLookup>,
    pub routing: Arc<dyn Routing>,
    pub stamps: Arc<dyn ErrorStamps>,
    pub fallbacks: Arc<dyn FallbackRuns>,
    pub helpers: Arc<dyn FallbackStreamHelpers>,
    pub streams: Arc<dyn StreamWrappers>,
    pub reasoning: Arc<dyn ReasoningSteps>,
    pub compaction: Arc<dyn Compaction>,
    pub scheduler: Arc<dyn Schedulers>,
    pub metrics: Arc<dyn RouterMetrics>,
    pub clients: Arc<dyn DeploymentClients>,
    pub prompts: Arc<dyn PromptManagement>,
    pub silent: SilentExperiments,
    pub clock: Arc<dyn WrapperClock>,
    pub metadata: Arc<dyn ResponseMetadataUpdater>,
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
        self.counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(model.to_owned())
            .or_default()
            .bump(kind);
    }

    // initial_kwargs.get(key, self.key): a request may carry its own chain, and an explicit null is one.
    pub(crate) fn fallback_run(
        &self,
        request: RequestMap,
        caller: Option<Arc<UserAPIKeyAuth>>,
    ) -> FallbackRun {
        let settings = self.settings.as_ref();
        // self.fallbacks is what update_settings last set, the startup value until then
        let router = self.parts.fallbacks.router_chains();
        let ordinary = router.fallbacks.as_ref().unwrap_or(&settings.fallbacks);
        let window = router
            .context_window_fallbacks
            .as_ref()
            .unwrap_or(&settings.context_window_fallbacks);
        let policy = &settings.content_policy_fallbacks;
        FallbackRun {
            fallbacks: chain(&request, "fallbacks", ordinary),
            context_window_fallbacks: chain(&request, "context_window_fallbacks", window),
            content_policy_fallbacks: chain(&request, "content_policy_fallbacks", policy),
            include_fallback_errors: matches!(
                request.get(INCLUDE_FALLBACK_ERRORS),
                Some(Json::Bool(true))
            ),
            request,
            caller,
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

    // Router.acompletion: prompt management first, then the priority queue, then the fallback walk.
    pub async fn acompletion(
        &self,
        mut request: RequestMap,
        logging: Option<&LoggingHandle>,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<AsyncAnswer, RouterError> {
        let parts = self.parts.as_ref();
        let model = prepare_call(&mut request, ASYNC_ATTEMPT)?;
        let stream = stream_flag(&request)?;
        request.insert(String::from("stream"), Json::Bool(stream));
        parts.fallbacks.update(&model, &mut request)?;
        let started = parts.clock.now();
        let scope = AttemptScope {
            logging: logging.cloned(),
            caller: caller.cloned().map(Arc::new),
        };
        if parts.prompts.is_prompt_management_model(&model) {
            return parts
                .prompts
                .factory(PromptCalls(self, &scope), request)
                .await;
        }
        // Only an integer priority schedules the call; any other given value takes the fallback walk.
        let priority = match request.get("priority") {
            None | Some(Json::Null) => self.settings.default_priority,
            Some(Json::Number(number)) => number.as_i64(),
            Some(_) => None,
        };
        let answer = match priority {
            Some(value) => {
                // schedule_acompletion binds priority to its own argument, so the queued call never sees it.
                request.shift_remove("priority");
                let router = self.clone();
                let call = Arc::new(QueuedCompletion { router, scope });
                parts.scheduler.schedule(request, value, call).await?
            }
            None => PromptCalls(self, &scope).with_fallbacks(request).await?,
        };
        parts
            .metrics
            .service_success(RouterService::ACompletion, started, parts.clock.now());
        Ok(answer)
    }

    // Router._acompletion: one attempt, from the deployment pick to the error stamps.
    pub async fn acompletion_attempt(
        &self,
        request: RequestMap,
        compaction: &Arc<dyn CallCompaction>,
        scope: &AttemptScope,
    ) -> Result<AsyncAnswer, RouterError> {
        let mut context = begin_attempt(self, compaction, scope, request).await?;
        match complete_attempt(self, compaction, &mut context).await {
            Ok(answer) => Ok(answer),
            Err(error) => {
                let deployment = Some(&context.deployment);
                let deployed = text_field(&context.deployment.litellm_params, "model").ok();
                Err(attempt_error(
                    self,
                    error,
                    deployment,
                    context.model_name.as_ref().and(deployed),
                    &context.request,
                ))
            }
        }
    }

    // Router.completion: no priority, no prompt management, no compaction and no service timing.
    pub async fn completion(
        &self,
        mut request: RequestMap,
        logging: Option<&LoggingHandle>,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<SyncAnswer, RouterError> {
        let model = prepare_call(&mut request, SYNC_ATTEMPT)?;
        self.parts.fallbacks.update(&model, &mut request)?;
        let scope = AttemptScope {
            logging: logging.cloned(),
            caller: caller.cloned().map(Arc::new),
        };
        run_sync_fallbacks(self, scope, request).await
    }

    // ast-grep-ignore: no-long-names
    pub async fn batch_one_model_multiple_requests(
        &self,
        request: &RequestMap,
        logging: Option<&LoggingHandle>,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<Vec<Result<AsyncAnswer, RouterError>>, RouterError> {
        // Router.abatch_completion_one_model_multiple_requests: one acompletion per message list.
        let _model = text_field(request, "model")?;
        let Some(Json::List(batches)) = request.get("messages") else {
            return Err(RouterError::from(
                "the messages value must be a list of message lists",
            ));
        };
        let mut calls = Vec::with_capacity(batches.len());
        for messages in batches {
            let mut single = request.clone();
            single.insert(String::from("messages"), messages.clone());
            calls.push(async move { self.acompletion(single, logging, caller).await });
        }
        Ok(join_all(calls).await)
    }

    // Router.abatch_completion_fastest_response: the first model group to answer, the rest cancelled.
    pub async fn batch_fastest_response(
        &self,
        request: &RequestMap,
        logging: Option<&LoggingHandle>,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<AsyncAnswer, RouterError> {
        let models = text_field(request, "model")?;
        let mut pending = FuturesUnordered::new();
        for model_name in models.split(',').map(str::trim) {
            let mut single = request.clone();
            single.insert(String::from("model"), Json::Text(model_name.to_owned()));
            let router = self.clone();
            pending.push(async move { router.acompletion(single, logging, caller).await });
        }
        while let Some(result) = pending.next().await {
            if let Ok(answer) = result {
                return Ok(stamp_fastest(answer));
            }
        }
        Err(RouterError::from("All tasks failed"))
    }
}
