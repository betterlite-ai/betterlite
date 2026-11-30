use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use crate::alerting::runtime::AlertRuntime;
use crate::failure_hook::alerts::ProxyAlerts;
use crate::failure_hook::hook::{FailureHook, FailureHookInput};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::caps::{CallbackCache, CallbackCapabilities};
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::hook_execution::during_call::during_call_hook;
use crate::guardrails::hook_execution::execute::{CallContext, HookExecution};
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pipeline_slots::deferral::DeferralContext;
use crate::guardrails::pipeline_slots::model_guardrails::DeploymentGuardrails;
use crate::guardrails::pipeline_slots::streaming::PipelineCallbacks;
use crate::guardrails::post_call_hooks::PostCallServices;
use crate::guardrails::post_call_hooks::chunk::{A2aText, StreamTranslationSource};
use crate::guardrails::post_call_hooks::headers::response_headers_hook;
use crate::guardrails::post_call_hooks::success::post_call_success_hook;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::pipelines::PreCallPipelines;
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::guardrails::pre_call_hook::walk::ports::{
    AlertHooks, PreCallMode, PreCallRequest, PreCallServiceLogging,
};
use crate::passthrough::EndpointType;
use crate::proxy_logging::ports::{DuringCall, ProxyHooks, RequestStatusWriter, SuccessCall};

pub struct LimiterCallbacks {
    pub success: Arc<dyn CallbackLogger>,
    pub failure: Arc<dyn CallbackLogger>,
    pub proxy_hook: Arc<dyn ProxyCallback>,
}

pub trait LimiterCallbackFactory<Limiter>: Send + Sync {
    fn build(&self, limiter: &Arc<Limiter>, stash: &Arc<RequestStashSlot>) -> LimiterCallbacks;
}

pub struct LimiterHookSet<Limiter> {
    pub limiter: Arc<Limiter>,
    pub stash: Arc<RequestStashSlot>,
    pub callbacks: LimiterCallbacks,
}

impl<Limiter> LimiterHookSet<Limiter> {
    #[must_use]
    pub fn assemble(
        factory: &dyn LimiterCallbackFactory<Limiter>,
        limiter: Arc<Limiter>,
        stash: Arc<RequestStashSlot>,
    ) -> Self {
        let callbacks = factory.build(&limiter, &stash);
        Self {
            limiter,
            stash,
            callbacks,
        }
    }
}

pub type BuiltinProxyHook =
    Arc<dyn Fn(&Arc<DualCache<LocalMemoryOps>>) -> Arc<dyn ProxyCallback> + Send + Sync>;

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
    let pipelines: Arc<dyn PreCallPipelines> = Arc::clone(&parts.pipelines);
    let pre_call = PreCallHook::new(
        pipelines,
        Arc::clone(&parts.execution),
        alerts,
        parts.service_logging,
        cache,
    );
    LiveProxyHooks {
        pre_call: Arc::new(pre_call),
        execution: parts.execution,
        post_call: Arc::new(post_call),
        failure: parts.failure,
    }
}

fn run_during<'call>(
    execution: &'call HookExecution,
    call: DuringCall<'call>,
) -> BoxFuture<'call, Result<(), ProxyHookError>> {
    let context = CallContext {
        user_api_key_dict: Some(call.key),
        call_type: call.call_type,
    };
    Box::pin(during_call_hook(
        execution,
        call.capabilities,
        call.data,
        context,
    ))
}

fn run_success<'call>(
    post_call: &'call PostCallServices,
    call: SuccessCall<'call>,
) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
    Box::pin(post_call_success_hook(
        post_call,
        call.data,
        call.key,
        call.response,
        call.capabilities,
    ))
}

impl ProxyHooks for LiveProxyHooks {
    fn pre_call_hook<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
        data: Option<JsonMap>,
        call_type: CallType,
        endpoint_type: EndpointType,
        callbacks: &'call [Arc<dyn ProxyCallback>],
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(self.pre_call.run(
            Some(key),
            data,
            callbacks,
            PreCallRequest {
                call_type,
                mode: PreCallMode::Full,
                endpoint_type,
                logging: None,
            },
        ))
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        run_during(&self.execution, call)
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        run_success(&self.post_call, call)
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
        data: &'call JsonMap,
        key: &'call UserAPIKeyAuth,
        response: &'call JsonValue,
        request_headers: Option<&'call BTreeMap<String, String>>,
        capabilities: &'call CallbackCapabilities,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(async move {
            response_headers_hook(data, key, response, request_headers, capabilities)
        })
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
        Box::pin(ProxyAlerts::update_request_status(self, call_id, status))
    }
}
