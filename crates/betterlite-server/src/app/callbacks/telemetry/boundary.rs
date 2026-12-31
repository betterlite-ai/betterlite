use super::auth::RequestState;
use super::request::Observation;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, ProxyCallback, ProxyCallbackSource,
};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_logging::logging_pre_post::hooks::{ApiCallLogger, PreCallEvent};
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use opentelemetry::{Context, trace::TraceContextExt as _};
use std::future::ready;
use std::sync::Arc;

pub(super) struct Source(pub(super) Arc<dyn ProxyCallback>);
impl ProxyCallbackSource for Source {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let callback = Arc::clone(&self.0);
        Box::pin(ready(vec![callback]))
    }
}

pub(super) struct Boundary(pub(super) CallbackHooks);

#[async_trait]
impl ProxyCallback for Boundary {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.moderation = true;
        hooks
    }
    fn class_name(&self) -> &str {
        "OpenTelemetryV2"
    }
    fn is_base_logger(&self) -> bool {
        false
    }
    fn enforces_request_content(&self) -> bool {
        false
    }
    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }
    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    // ProxyLogging runs this hook during dispatch, after the entire pre-call chain has rewritten the request.
    async fn moderation(
        &self,
        data: &mut JsonMap,
        _key: Option<&UserAPIKeyAuth>,
        kind: HookCallType,
    ) -> Result<(), ProxyHookError> {
        let current = Context::current();
        let Some(state) = current.get::<Arc<RequestState>>() else {
            return Ok(());
        };
        let logger: &dyn ApiCallLogger = match &self.0 {
            CallbackHooks::Generic(logger) => logger.as_ref(),
            CallbackHooks::Langfuse(logger) => logger.as_ref(),
            CallbackHooks::LangfuseContent(logger) => {
                if current.span().is_recording()
                    && matches!(
                        kind,
                        HookCallType::Known(CallType::Acompletion | CallType::AnthropicMessages)
                    )
                {
                    let observation = Observation::new(
                        data,
                        Arc::clone(logger),
                        kind == HookCallType::Known(CallType::AnthropicMessages),
                    );
                    let _captured = state.observation.set(observation);
                }
                logger.as_ref()
            }
        };
        if let Err(error) = log_call(logger, data) {
            tracing::debug!(%error,"could not start the OpenTelemetry call");
        }
        Ok(())
    }
}

fn log_call(logger: &dyn ApiCallLogger, data: &JsonMap) -> Result<(), serde_json::Error> {
    let mut details = JsonMap::new();
    for field in [
        "litellm_call_id",
        "model",
        "standard_callback_dynamic_params",
    ] {
        if let Some(value) = data.get(field) {
            details.insert(field.to_owned(), value.clone());
        }
    }
    let params: JsonMap = ["metadata", "litellm_metadata", "litellm_session_id"]
        .into_iter()
        .filter_map(|field| {
            data.get(field)
                .map(|value| (field.to_owned(), value.clone()))
        })
        .collect();
    details.insert("litellm_params".to_owned(), serde_json::to_value(params)?);
    let event = PreCallEvent {
        model: data
            .get("model")
            .and_then(|value| value.as_str())
            .unwrap_or_default(),
        messages: &Json::Null,
        details: &serde_json::from_value(serde_json::to_value(details)?)?,
    };
    if let Err(error) = logger.log_pre_api_call(&event) {
        tracing::debug!(%error,"OpenTelemetry pre-call hook failed");
    }
    Ok(())
}
