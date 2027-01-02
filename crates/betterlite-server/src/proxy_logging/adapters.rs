pub mod builtin;
pub mod limiter;
pub mod prompt_cache;
pub mod skills;

use crate::app::inference::prompt_runtime::pre_call as logged_hook;
use betterlite_logging::registry::identity::CallbackIdentity;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use crate::alerting::runtime::AlertRuntime;
use crate::auth::auth_headers::lowercased_headers;
use crate::failure_hook::alerts::ProxyAlerts;
use crate::failure_hook::hook::{FailureHook, FailureHookInput};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::hook_execution::during_call::during_call_hook as call_hook;
use crate::guardrails::hook_execution::execute::{CallContext, HookExecution};
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pipeline_slots::deferral::DeferralContext;
use crate::guardrails::pipeline_slots::model_guardrails::DeploymentGuardrails;
use crate::guardrails::pipeline_slots::streaming::PipelineCallbacks;
use crate::guardrails::post_call_hooks::PostCallServices;
use crate::guardrails::post_call_hooks::chunk::{
    A2aText, StreamTranslationSource, post_call_streaming_chunk,
};
use crate::guardrails::post_call_hooks::headers::response_headers_hook;
use crate::guardrails::post_call_hooks::success::post_call_success_hook;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::guardrails::pre_call_hook::walk::ports::{
    AlertHooks, EndpointPreCallHook, PreCallMode, PreCallServiceLogging,
};
use crate::proxy_logging::adapters::limiter::release::V3Release;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::ports::{
    ChunkCall, DuringCall, HeadersCall, PreCall, ProxyHooks, RequestStatusWriter, SuccessCall,
    SuccessFuture,
};
use crate::sse_error_frames::exception_detail_parts;
use crate::stream_chunks::StreamItem;

pub struct LimiterCallbacks {
    pub before_hooks: Mutex<Vec<CallbackIdentity>>,
    pub success: Arc<dyn CallbackLogger>,
    pub failure: Arc<dyn CallbackLogger>,
    pub proxy_hook: Arc<dyn ProxyCallback>,
    pub endpoint_hook: Arc<dyn EndpointPreCallHook>,
    pub release: V3Release,
}

pub trait LimiterCallbackFactory<Limiter>: Send + Sync {
    fn build(&self, limiter: &Arc<Limiter>, stashes: &Arc<RequestStashes>) -> LimiterCallbacks;
}

pub struct LimiterHookSet<Limiter> {
    pub limiter: Arc<Limiter>,
    pub stashes: Arc<RequestStashes>,
    pub callbacks: LimiterCallbacks,
}

impl<Limiter> LimiterHookSet<Limiter> {
    #[must_use]
    pub fn assemble(
        factory: &dyn LimiterCallbackFactory<Limiter>,
        limiter: Arc<Limiter>,
        stashes: Arc<RequestStashes>,
    ) -> Self {
        let callbacks = factory.build(&limiter, &stashes);
        Self {
            limiter,
            stashes,
            callbacks,
        }
    }
}

pub type BuiltinProxyHook =
    Arc<dyn Fn(&Arc<DualCache<LocalMemoryOps>>) -> Arc<dyn ProxyCallback> + Send + Sync>;

const RATE_LIMITED_ERROR_TYPE: &str = "throttling_error";

#[must_use]
pub(crate) fn rate_limited_exception(limited: &ProxyRateLimitError) -> ProxyException {
    let headers: BTreeMap<String, String> = limited
        .headers
        .as_ref()
        .map_or_else(BTreeMap::new, lowercased_headers);
    let (_message, fields) = exception_detail_parts(&limited.detail);
    ProxyException::new(ProxyExceptionInit {
        message: limited.message.clone(),
        error_type: String::from(RATE_LIMITED_ERROR_TYPE),
        param: None,
        code: ExceptionCode::Status(429_i64),
        headers,
        openai_code: None,
        provider_specific_fields: fields.unwrap_or_default(),
    })
}

pub struct RuntimeAlertHooks {
    pub runtime: Arc<AlertRuntime>,
    pub tasks: TaskTracker,
}

impl AlertHooks for RuntimeAlertHooks {
    fn start_hanging_request_check(&self, data: Option<JsonMap>) {
        let Some(params) = data.and_then(|body| {
            serde_json::from_value::<IndexMap<String, DecisionJson>>(JsonValue::Object(body)).ok()
        }) else {
            return;
        };
        let check = Arc::clone(&self.runtime.snapshot().hanging_check);
        let _task = self.tasks.spawn(async move {
            if let Err(error) = check.add_hanging_request(Some(&params)).await {
                tracing::debug!(%error, "the hanging request check could not record the request");
            }
        });
    }
}

pub struct HookParts {
    pub pipelines: Arc<PipelineExecution>,
    pub execution: Arc<HookExecution>,
    pub service_logging: Option<Arc<dyn PreCallServiceLogging>>,
    pub deferral: Arc<dyn DeferralContext + Send + Sync>,
    pub deployments: Option<Arc<dyn DeploymentGuardrails + Send + Sync>>,
    pub pipeline_callbacks: Arc<dyn PipelineCallbacks + Send + Sync>,
    pub a2a_text: Arc<dyn A2aText>,
    pub stream_translation: Arc<dyn StreamTranslationSource>,
    pub failure: Arc<FailureHook>,
}

pub struct LiveProxyHooks {
    pub pre_call: Arc<PreCallHook>,
    pub execution: Arc<HookExecution>,
    pub post_call: Arc<PostCallServices>,
    pub failure: Arc<FailureHook>,
}

#[must_use]
pub fn assemble_hooks(
    parts: HookParts,
    cache: Arc<CallbackCache>,
    alerts: Arc<dyn AlertHooks>,
) -> LiveProxyHooks {
    let post_call = PostCallServices {
        pipelines: Arc::clone(&parts.pipelines),
        deferral: parts.deferral,
        deployments: parts.deployments,
        pipeline_callbacks: parts.pipeline_callbacks,
        a2a_text: parts.a2a_text,
        stream_translation: parts.stream_translation,
    };
    LiveProxyHooks {
        pre_call: Arc::new(PreCallHook::new(
            parts.pipelines,
            Arc::clone(&parts.execution),
            alerts,
            parts.service_logging,
            cache,
        )),
        execution: parts.execution,
        post_call: Arc::new(post_call),
        failure: parts.failure,
    }
}

pub struct LiveHooks {
    pub hooks: Option<Arc<dyn ProxyHooks>>,
    pub pre_call: Option<Arc<PreCallHook>>,
}

#[must_use]
pub fn live_hooks(
    parts: Option<HookParts>,
    cache: Arc<CallbackCache>,
    alerts: Arc<dyn AlertHooks>,
) -> LiveHooks {
    let Some(hook_set) = parts else {
        return LiveHooks {
            hooks: None,
            pre_call: None,
        };
    };
    let live = assemble_hooks(hook_set, cache, alerts);
    let pre_call = Some(Arc::clone(&live.pre_call));
    let hooks: Arc<dyn ProxyHooks> = Arc::new(live);
    LiveHooks {
        hooks: Some(hooks),
        pre_call,
    }
}

fn run_during_hook<'call>(
    execution: &'call HookExecution,
    call: DuringCall<'call>,
) -> BoxFuture<'call, Result<(), ProxyHookError>> {
    let DuringCall { data, .. } = call;
    let context = CallContext {
        user_api_key_dict: Some(call.key),
        call_type: call.call_type,
    };
    Box::pin(call_hook(execution, call.capabilities, data, context))
}

impl ProxyHooks for LiveProxyHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(async move {
            logged_hook::run(&self.pre_call, call, PreCallMode::Full)
                .await
                .map_err(ProxyHookError::from)
        })
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        run_during_hook(&self.execution, call)
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> SuccessFuture<'call> {
        Box::pin(post_call_success_hook(
            &self.post_call,
            call.data,
            call.key,
            call.response,
            call.capabilities,
        ))
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        Box::pin(self.failure.post_call_failure_hook(input))
    }

    // ast-grep-ignore: no-long-names - the name LiteLLM's route calls it by
    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(response_headers_hook(
            call.data,
            call.key,
            call.response,
            call.request_headers,
            call.capabilities,
        ))
    }

    fn post_call_streaming_hook<'call>(
        &'call self,
        call: ChunkCall<'call>,
    ) -> BoxFuture<'call, Result<StreamItem, ProxyHookError>> {
        let future = post_call_streaming_chunk(&self.post_call, call.chunk, call.capabilities);
        Box::pin(future)
    }

    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        self.pre_call.set_prompt_templates(templates);
    }
}

impl RequestStatusWriter for ProxyAlerts {
    fn update_request_status<'call>(
        &'call self,
        call_id: &'call str,
        status: RequestStatus,
    ) -> BoxFuture<'call, ()> {
        Box::pin(Self::update_request_status(self, call_id, status))
    }
}
