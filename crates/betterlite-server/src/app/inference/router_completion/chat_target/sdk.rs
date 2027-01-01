use std::sync::{Arc, PoisonError};
use std::time::Instant;

use betterlite_bedrock::aws_settings::AUTHENTICATION_PARAMS;
use betterlite_config::types::LiteLlmParams;
use betterlite_logging::logging_failure::FailureClock;
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_models::decisions::Json;
use betterlite_models::params::{ParameterError, ParameterMapping};
use betterlite_models::resolution::{ResolutionError, ResolutionRequest, ResolvedModel, resolve};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, field_error, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::ports::{
    ChatPolicy, CompletionLogging, EnvironmentUpdate, ModelMetadata, ParameterMappingRequest,
    ProviderLookup,
};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::{Deadline, Runtime};

use super::{ChatTarget, Client, Leg, LoggedTarget, handoff, text};
use crate::app::inference::attempt_logging::record_attempt;
use crate::app::inference::completion_target::CompletionError;
use crate::app::inference::completion_target::targets::{
    Attempt, CallKind, DeploymentPick as _, call_target,
};
use crate::app::inference::router_completion::deadlines::{
    bounded_calls, ordinary_timeout, seconds,
};
use crate::app::inference::router_completion::identity::STARTUP_INDEX;
use crate::app::inference::sdk_hooks::{SdkHooks, chat::GatewayContinuation};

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
        self.rows.with_context(|context| resolve(&lookup, context))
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
    deployment.timeout = value
        .duration("timeout")
        .map_err(|_error| field_error("timeout", "a non-negative duration"))?;
    deployment.timeout_seconds = value.0;
    Ok(())
}

impl LoggedTarget {
    pub(super) async fn dispatch(
        &self,
        request: RequestMap,
        log: Option<(&LoggingHandle, Arc<dyn FailureClock>)>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let (ready, arguments) = self.picker.clone().prepare(request).await?;
        let deployment = ready.pick(&arguments)?;
        if matches!(ready.leg, Leg::Blocking) {
            return dispatch(&ready, arguments, log, attempt, deployment).await;
        }
        let hooks = SdkHooks::snapshot(&self.callbacks, &self.failure.proxy_logging)
            .map_err(|error| plain_error(&error.to_string()))?;
        let (logging, clock) = log.unzip();
        let gateway = GatewayContinuation {
            target: ready,
            hooks,
            deployment,
            logging: logging.cloned(),
            clock,
        };
        let modified = gateway.pre_call(&arguments).await?;
        gateway.send(modified, attempt).await
    }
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
    let bridge = picker.client.bridge();
    // Client initialization is bounded separately. Each provider send gets the selected timeout.
    let deadline = Deadline(deployment.timeout);
    let (provider, logging) = handoff::attach(calls, &deployment, log);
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
    request: RequestMap,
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
    call_target(picker, request, logging, kind).await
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
