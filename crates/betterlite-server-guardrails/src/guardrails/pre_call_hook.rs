use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use crate::guardrails::pipeline_executor::data::RECORDS_KEY;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_guardrails::guardrail_records::{
    error::GuardrailSpanError,
    record::{GuardrailInvocationRecord, GuardrailSpanSink},
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use opentelemetry::Context;

use self::metadata::process_guardrail_metadata;
use self::pipelines::PreCallPipelines;
use self::prompt::PromptTemplates;
use self::walk::PreCallWalk;
use self::walk::ports::{
    AlertHooks, EndpointPreCallHook, PreCallMode, PreCallRequest, PreCallServiceLogging,
};
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::hook_execution::execute::HookExecution;
use crate::guardrails::hook_execution::sensitive_route::handle_sensitive_data_route;

pub mod metadata;
pub mod pipelines;
pub mod prompt;
pub mod walk;

pub(crate) mod tests;

// A request-scoped observer also sees decisions on requests a blocking hook discards.
pub struct EvaluationSink(pub Arc<dyn Fn(&JsonMap) + Send + Sync>);

pub fn record_evaluations(data: &JsonMap) {
    if let Some(sink) = Context::current().get::<EvaluationSink>() {
        (sink.0)(data);
    }
}

// LiteLLM's ProxyLogging, limited to the pre-call hook and what that hook calls.
pub struct PreCallHook {
    pub(crate) pipelines: Arc<dyn PreCallPipelines>,
    pub(crate) hooks: Arc<HookExecution>,
    pub(crate) alerts: Arc<dyn AlertHooks>,
    // None while no service logger has been registered, which LiteLLM checks with hasattr
    pub(crate) service_logging: Option<Arc<dyn PreCallServiceLogging>>,
    pub(crate) cache: Arc<CallbackCache>,
    pub(crate) prompt_templates: RwLock<Option<Arc<dyn PromptTemplates>>>,
    pub(crate) endpoint_pre_call: RwLock<Option<Arc<dyn EndpointPreCallHook>>>,
}

impl PreCallHook {
    #[must_use]
    pub fn new(
        pipelines: Arc<dyn PreCallPipelines>,
        hooks: Arc<HookExecution>,
        alerts: Arc<dyn AlertHooks>,
        service_logging: Option<Arc<dyn PreCallServiceLogging>>,
        cache: Arc<CallbackCache>,
    ) -> Self {
        Self {
            pipelines,
            hooks: Arc::new(HookExecution {
                unified: Arc::clone(&hooks.unified),
                balancer: Arc::clone(&hooks.balancer),
                bases: Arc::clone(&hooks.bases),
                recorder: Arc::clone(&hooks.recorder),
                metrics: hooks.metrics.as_ref().map(Arc::clone),
                sensitive_routing: hooks.sensitive_routing.as_ref().map(Arc::clone),
                clock: Arc::clone(&hooks.clock),
                sink: Arc::new(PreCallSpans(hooks)),
            }),
            alerts,
            service_logging,
            cache,
            prompt_templates: RwLock::new(None),
            endpoint_pre_call: RwLock::new(None),
        }
    }

    // B8399 installs the registry adapter after callback initialization, since prompts load later
    pub fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        let mut slot = self
            .prompt_templates
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(templates);
    }

    // the v3 parallel request limiter is the one callback whose pre-call hook reads the endpoint type
    pub fn set_endpoint_pre_call_hook(&self, hook: Arc<dyn EndpointPreCallHook>) {
        let mut slot = self
            .endpoint_pre_call
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(hook);
    }

    #[must_use]
    fn prompt_templates(&self) -> Option<Arc<dyn PromptTemplates>> {
        self.prompt_templates
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    fn endpoint_hook(&self) -> Option<Arc<dyn EndpointPreCallHook>> {
        self.endpoint_pre_call
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    // LiteLLM's ProxyLogging.pre_call_hook, with its callbacks already resolved by the caller
    pub async fn run(
        &self,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        data: Option<JsonMap>,
        callbacks: &[Arc<dyn ProxyCallback>],
        request: PreCallRequest<'_>,
    ) -> Result<Option<JsonMap>, ProxyHookError> {
        let PreCallRequest {
            call_type,
            mode,
            endpoint_type,
            logging,
        } = request;
        if !matches!(mode, PreCallMode::GuardrailsOnly) {
            self.alerts.start_hanging_request_check(data.clone());
        }
        let Some(mut request_data) = data else {
            return Ok(None);
        };
        let walk = PreCallWalk {
            hook: self,
            user_api_key_dict,
            call_type,
            mode,
            endpoint_type,
        };
        let outcome = walk.walk(callbacks, &mut request_data, logging).await;
        record_evaluations(&request_data);
        self.finish(outcome, request_data, user_api_key_dict).await
    }

    async fn finish(
        &self,
        outcome: Result<(), ProxyHookError>,
        mut data: JsonMap,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
    ) -> Result<Option<JsonMap>, ProxyHookError> {
        match outcome {
            Ok(()) => Ok(Some(data)),
            Err(ProxyHookError::SensitiveDataRoute(route)) => {
                handle_sensitive_data_route(
                    self.hooks.as_ref(),
                    &route,
                    &mut data,
                    user_api_key_dict,
                )
                .await;
                process_guardrail_metadata(self.hooks.as_ref(), &mut data);
                Ok(Some(data))
            }
            Err(error) => {
                process_guardrail_metadata(self.hooks.as_ref(), &mut data);
                Err(error)
            }
        }
    }
}

// Decorated native hooks emit the decision before a raw snapshot is discarded.
struct PreCallSpans(Arc<HookExecution>);

impl GuardrailSpanSink for PreCallSpans {
    fn emit(&self, record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        if let Some(sink) = Context::current().get::<EvaluationSink>()
            && let Ok(bucket) = serde_json::to_value(BTreeMap::from([(RECORDS_KEY, [record])]))
        {
            (sink.0)(&JsonMap::from_iter([("metadata".to_owned(), bucket)]));
        }
        self.0.sink.emit(record)
    }
}
