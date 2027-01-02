use std::sync::{Arc, PoisonError};
use std::time::Instant;

use betterlite_bedrock::aws_settings::AUTHENTICATION_PARAMS;
use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_config::types::LiteLlmParams;
use betterlite_logging::logging_failure::FailureClock;
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_models::decisions::Json;
use betterlite_models::params::{ParameterError, ParameterMapping};
use betterlite_models::resolution::{ResolutionError, ResolutionRequest, ResolvedModel, resolve};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::routing_timeouts::seconds::{COMPLETION_FALLBACK, Seconds};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, field_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::ports::{
    ChatPolicy, CompletionLogging, EnvironmentUpdate, ModelMetadata, ParameterMappingRequest,
    ProviderLookup,
};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::{Deadline, Runtime};
use opentelemetry::{Context, context::FutureExt as _};

use super::{ChatTarget, Client, Leg, RowInputs, handoff, text};
use crate::app::inference::attempt_logging::record_attempt;
use crate::app::inference::completion_target::CompletionError;
use crate::app::inference::completion_target::targets::{
    Attempt, CallKind, DeploymentPick, call_target,
};
use crate::app::inference::provider_chat_step::attempt::ProviderAttempt;
use crate::app::inference::router_completion::deadlines::{
    bounded_calls, ordinary_timeout, seconds,
};
use crate::app::inference::router_completion::identity::STARTUP_INDEX;

struct Prepared<'call>(Option<&'call LoggingHandle>);

impl CompletionLogging for Prepared<'_> {
    fn update_environment(&self, update: &EnvironmentUpdate<'_>) {
        let Some(handle) = self.0 else {
            return;
        };
        let mut params = RequestMap::new();
        let call = update.litellm_params;
        if let Some(base) = &call.api_base {
            params.insert("api_base".to_owned(), Json::Text(mask_api_base(base)));
        }
        // The logging handle merges updates, so an absent ID must clear the previous attempt's value.
        for (key, value) in [
            ("litellm_session_id", &call.litellm_session_id),
            ("litellm_trace_id", &call.litellm_trace_id),
        ] {
            params.insert(key.to_owned(), value.clone().map_or(Json::Null, Json::Text));
        }
        params.insert(
            "no-log".to_owned(),
            Json::Bool(call.no_log.unwrap_or_default()),
        );
        let mut additional_params = RequestMap::new();
        if let Some(provider) = update.custom_llm_provider {
            let value = Json::Text(provider.to_owned());
            params.insert("custom_llm_provider".to_owned(), value.clone());
            additional_params.insert("custom_llm_provider".to_owned(), value);
        }
        let details = CallUpdate {
            model: Some(update.model.to_owned()),
            user: update.user.map(str::to_owned),
            optional_params: update.optional_params.clone(),
            additional_params,
        };
        let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(error) = update_environment_variables(&mut state, &params, details) {
            tracing::error!(%error, "could not record the prepared completion");
        }
    }
}

impl ModelMetadata for ChatTarget {
    fn resolve_provider(
        &self,
        request: &ProviderLookup<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        let lookup = ResolutionRequest {
            model: request.model,
            custom_llm_provider: request.custom_llm_provider,
            api_base: request.api_base,
            api_key: request.api_key,
        };
        RowInputs::with_context(&self.rows, |context| resolve(&lookup, context))
    }

    fn chat_policy<'config>(
        &'config self,
        model: &str,
        provider: &str,
        base_model: Option<&str>,
    ) -> ChatPolicy<'config> {
        ModelMetadata::chat_policy(&self.client.metadata, model, provider, base_model)
    }

    fn parameter_mapping(
        &self,
        request: &ParameterMappingRequest<'_>,
    ) -> Result<ParameterMapping, ParameterError> {
        ModelMetadata::parameter_mapping(&self.client.metadata, request)
    }
}

// The SDK deadline and the HTTP client must agree on the merged timeout, including on a retry.
pub(super) fn apply_timeout(
    request: &RequestMap,
    deployment: &mut ChatDeployment,
) -> Result<(), CallError> {
    let value = if matches!(request.get("stream"), Some(Json::Bool(true)))
        && let Some(stream) = seconds(request, "stream_timeout")?
    {
        stream
    } else if let Some(ordinary) = ordinary_timeout(request, None)? {
        ordinary
    } else {
        return Ok(());
    };
    set_timeout(deployment, value)
}

fn set_timeout(deployment: &mut ChatDeployment, value: Seconds) -> Result<(), CallError> {
    deployment.timeout = value
        .duration("timeout")
        .map_err(|_error| field_error("timeout", "a non-negative duration"))?;
    deployment.timeout_seconds = value.0;
    Ok(())
}

fn strip_router_fields(request: &mut RequestMap, bedrock: bool) {
    request.shift_remove(STARTUP_INDEX);
    request.shift_remove("client_side_timeout");
    if bedrock {
        request.retain(|name, _| !AUTHENTICATION_PARAMS.contains(&name.as_str()));
    }
}

pub(in crate::app::inference) async fn dispatch(
    picker: &ChatTarget,
    mut request: RequestMap,
    log: Option<(&LoggingHandle, Arc<dyn FailureClock>)>,
    attempt: Attempt,
    deployment: ChatDeployment,
) -> Result<CallOutcome, CallError> {
    let started = Instant::now();
    let calls = bounded_calls(picker, &deployment, &request).await?;
    strip_router_fields(&mut request, calls.attempt.bedrock.is_some());
    let mut bridge = picker.client.bridge();
    // Client initialization is bounded separately. Each provider send gets the selected timeout.
    let deadline = Deadline(deployment.timeout);
    let (provider, logging) = handoff::attach(calls, &deployment, log);
    bridge.2.logging = logging.cloned();
    let usage = provider.executor.mock.usage;
    let mut inner = picker
        .client
        .target(deployment, &bridge, &deadline, provider)?;
    inner.mock.usage = usage;
    let prepared = Prepared(logging);
    inner.ports.logging = &prepared;
    inner.ports.model_metadata = picker;
    let fake = Runtime { start: started };
    let asynchronous;
    let target: &dyn CallTarget = match picker.leg {
        Leg::Async => {
            asynchronous = AsyncCompletionTarget {
                inner,
                callbacks: &[],
                fake_stream: &fake,
            };
            &asynchronous
        }
        Leg::Blocking => &inner,
    };
    match attempt {
        Attempt::Call => target.call(request, logging).await,
        Attempt::Retry => target.retry(request, logging).await,
    }
}

pub(super) async fn direct(
    picker: &ChatTarget,
    mut request: RequestMap,
    logging: Option<&LoggingHandle>,
    attempt: Attempt,
) -> Result<CallOutcome, CallError> {
    if let Some(handle) = logging {
        record_attempt(handle, &request)?;
    }
    let kind = match (picker.leg, attempt) {
        (Leg::Async, Attempt::Call) => CallKind::AsyncCall,
        (Leg::Async, Attempt::Retry) => CallKind::AsyncRetry,
        (Leg::Blocking, Attempt::Call) => CallKind::BlockingCall,
        (Leg::Blocking, Attempt::Retry) => CallKind::BlockingRetry,
    };
    let mut deployment = picker.pick(&request)?;
    // CompletionTimeout.resolve on a direct call reads timeout, then request_timeout, then the configured global or 600, never stream_timeout
    let global = picker.rows.defaults.request_timeout.map(Seconds);
    let resolved = ordinary_timeout(&request, None)?.or(global);
    let deadline = resolved.unwrap_or(COMPLETION_FALLBACK);
    set_timeout(&mut deployment, deadline)?;
    // the row's params came from this request, and the provider attempt below remaps them, as apply_model clears them on a routed call
    deployment.request_params = DeploymentRequestParams::default();
    // the OpenAI preparation a routed call gets (drops, reasoning, the provider hooks' inputs) rides in the context
    let provider = Box::pin(ProviderAttempt::new(
        &mut deployment,
        &mut request,
        &picker.client.calls,
        Some(deadline.0),
    ))
    .await
    .map_err(|error| error.classify(&deployment.litellm_model))?;
    let context = Context::current_with_value(Arc::new(provider));
    let picked = Picked {
        client: &picker.client,
        deployment,
    };
    call_target(&picked, request, logging, kind)
        .with_context(context)
        .await
}

// the row the provider attempt has already prepared, so the dispatch doesn't resolve it again
struct Picked<'call> {
    client: &'call Client,
    deployment: ChatDeployment,
}

impl DeploymentPick for Picked<'_> {
    fn client(&self) -> &Client {
        self.client
    }

    fn pick(&self, _request: &RequestMap) -> Result<ChatDeployment, CallError> {
        Ok(self.deployment.clone())
    }
}

pub(super) fn direct_key(
    client: &Client,
    request: &RequestMap,
    params: &LiteLlmParams,
) -> Result<String, CallError> {
    let provider = text(request, "custom_llm_provider");
    let lookup = ProviderLookup {
        model: params.model.as_deref().unwrap_or_default(),
        custom_llm_provider: provider.as_deref(),
        api_base: params.api_base.as_deref(),
        api_key: params.api_key.as_ref(),
    };
    client
        .metadata
        .resolve_provider(&lookup)
        .map(|resolved| resolved.model)
        .map_err(|error| client.deployment_error(lookup.model, CompletionError::Resolve(error)))
}
