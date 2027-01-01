use super::{auth::RequestState, request::Observation};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HeadersContext, HookOverrides, ProxyCallback, ProxyCallbackSource,
};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_logging::logging_pre_post::hooks::{ApiCallLogger, PreCallEvent};
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use opentelemetry::{Context, trace::TraceContextExt as _};
use std::{collections::BTreeMap, future::ready, sync::Arc};
pub(super) struct Source(pub(super) Arc<dyn ProxyCallback>);
impl ProxyCallbackSource for Source {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        Box::pin(ready(vec![Arc::clone(&self.0)]))
    }
}
pub(super) struct Boundary(pub(super) CallbackHooks);
#[async_trait]
impl ProxyCallback for Boundary {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.moderation = true;
        hooks.headers.response_headers = matches!(&self.0, CallbackHooks::LangfuseContent(_));
        hooks
    }
    fn class_name(&self) -> &'static str {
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
    // Chat cache hits bypass during_call but use the same response hook for JSON and SSE.
    async fn response_headers(
        &self,
        data: &JsonMap,
        _key: &UserAPIKeyAuth,
        _response: &JsonValue,
        _context: &HeadersContext<'_>,
    ) -> Result<BTreeMap<String, String>, ProxyHookError> {
        if let CallbackHooks::LangfuseContent(logger) = &self.0
            && let Some(state) = RequestState::current()
            && state.route.ends_with("/chat/completions")
            && Context::current().span().is_recording()
            && state.observation.get().is_none()
        {
            let input = Observation::new(data, Arc::clone(logger), false);
            let _saved = state.observation.set(Arc::new(input));
        }
        Ok(BTreeMap::new())
    }
    // ProxyLogging runs this hook during dispatch, after the entire pre-call chain has rewritten the request.
    async fn moderation(
        &self,
        data: &mut JsonMap,
        _key: Option<&UserAPIKeyAuth>,
        kind: HookCallType,
    ) -> Result<(), ProxyHookError> {
        let Some(state) = RequestState::current() else {
            return Ok(());
        };
        let logger: &dyn ApiCallLogger = match &self.0 {
            CallbackHooks::Generic(logger) => logger.as_ref(),
            CallbackHooks::Langfuse(logger) => logger.as_ref(),
            CallbackHooks::LangfuseContent(logger) => {
                let messages = kind == HookCallType::Known(CallType::AnthropicMessages);
                let chat = kind == HookCallType::Known(CallType::Acompletion);
                if Context::current().span().is_recording() && (messages || chat) {
                    let observation = Observation::new(data, Arc::clone(logger), messages);
                    let _captured = state.observation.set(Arc::new(observation));
                }
                logger.as_ref()
            }
        };
        if let Err(error) = log_call(logger, data, &state) {
            tracing::debug!(%error,"could not start the OpenTelemetry call");
        }
        Ok(())
    }
}

fn log_call(
    logger: &dyn ApiCallLogger,
    data: &JsonMap,
    state: &RequestState,
) -> Result<(), ResponseRewriteError> {
    let select = |keys: [&str; 3]| {
        keys.into_iter()
            .map(|key| transcode(&data.get(key)).map(|value| (key.to_owned(), value)))
            .collect::<Result<IndexMap<_, _>, _>>()
    };
    let headers = BTreeMap::from([("headers", &state.headers)]);
    let mut params = select(["metadata", "litellm_metadata", "litellm_session_id"])?;
    params.insert(String::from("proxy_server_request"), transcode(&headers)?);
    let call_fields = [
        "litellm_call_id",
        "model",
        "standard_callback_dynamic_params",
    ];
    let mut details = select(call_fields)?;
    details.insert(String::from("litellm_params"), Json::Object(params));
    let event = PreCallEvent {
        model: data.get("model").and_then(JsonValue::as_str).unwrap_or(""),
        messages: &Json::Null,
        details: &Json::Object(details),
    };
    if let Err(error) = logger.log_pre_api_call(&event) {
        tracing::debug!(%error,"OpenTelemetry pre-call hook failed");
    }
    Ok(())
}
