use std::sync::PoisonError;
use std::time::{Duration, Instant};

use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_models::decisions::Json;
use betterlite_models::params::{ParameterError, ParameterMapping};
use betterlite_models::resolution::{ResolutionError, ResolutionRequest, ResolvedModel, resolve};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_setup::function_setup::environment::{
    SetupEnvironment, setup_environment,
};
use betterlite_sdk::call_wrapper::error::{CallError, field_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::ports::{
    ChatPolicy, CompletionLogging, EnvironmentUpdate, ModelMetadata, ParameterMappingRequest,
    ProviderLookup,
};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::{Deadline, Runtime};

use super::dispatch::calls_for;
use super::{ChatTarget, Leg, model_info_id, seconds};
use crate::app::inference::completion_target::targets::Attempt;

// Only the end-user fallback and user-agent tags are needed. Never copy credentials or the rest of the body.
fn logged_proxy_request(request: &RequestMap) -> Json {
    let Some(Json::Object(proxy)) = request.get("proxy_server_request") else {
        return Json::Null;
    };
    let mut logged = RequestMap::new();
    for (section, field) in [("body", "user"), ("headers", "user-agent")] {
        if let Some(Json::Object(fields)) = proxy.get(section)
            && let Some(Json::Text(value)) = fields.get(field)
        {
            let selected = RequestMap::from([(field.to_owned(), Json::Text(value.clone()))]);
            logged.insert(section.to_owned(), Json::Object(selected));
        }
    }
    Json::Object(logged)
}

pub(super) fn attempt_environment(model: String, request: &RequestMap) -> SetupEnvironment {
    let mut environment = setup_environment(model, request);
    let params = &mut environment.litellm_params;
    let private = matches!(request.get("no-log"), Some(Json::Bool(true)));
    params.insert("no-log".to_owned(), Json::Bool(private));
    // Provider resolution can fail before the SDK has an environment to log.
    params.insert("custom_llm_provider".to_owned(), Json::Null);
    environment
        .update
        .additional_params
        .insert("custom_llm_provider".to_owned(), Json::Null);
    params.insert(
        "proxy_server_request".to_owned(),
        logged_proxy_request(request),
    );
    for key in ["model_info", "acompletion"] {
        if let Some(value) = request.get(key) {
            params.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(Json::Text(base)) = request.get("api_base") {
        params.insert("api_base".to_owned(), Json::Text(mask_api_base(base)));
    }
    for key in ["metadata", "litellm_metadata"] {
        if let Some(Json::Object(fields)) = params.get_mut(key)
            && let Some(Json::Text(base)) = fields.get_mut("api_base")
        {
            *base = mask_api_base(base);
        }
    }
    environment
}

struct Prepared<'call>(Option<&'call LoggingHandle>);

impl CompletionLogging for Prepared<'_> {
    fn update_environment(&self, prepared: &EnvironmentUpdate<'_>) {
        let Some(handle) = self.0 else {
            return;
        };
        let mut params = RequestMap::new();
        let call = prepared.litellm_params;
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
        if let Some(provider) = prepared.custom_llm_provider {
            let value = Json::Text(provider.to_owned());
            params.insert("custom_llm_provider".to_owned(), value.clone());
            additional_params.insert("custom_llm_provider".to_owned(), value);
        }
        let update = CallUpdate {
            model: Some(prepared.model.to_owned()),
            user: prepared.user.map(str::to_owned),
            optional_params: prepared.optional_params.clone(),
            additional_params,
        };
        let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(error) = update_environment_variables(&mut state, &params, update) {
            tracing::error!(%error, "could not record the prepared completion");
        }
    }
}

impl ModelMetadata for ChatTarget {
    fn resolve_provider(
        &self,
        lookup: &ProviderLookup<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        let tables = &self.rows.tables;
        let snapshot = tables.model_cost.load();
        let mut context = tables.context(&snapshot);
        context.globals.clone_from(&self.rows.globals);
        resolve(
            &ResolutionRequest {
                model: lookup.model,
                custom_llm_provider: lookup.custom_llm_provider,
                api_base: lookup.api_base,
                api_key: lookup.api_key,
            },
            &context,
        )
    }

    fn chat_policy<'config>(
        &'config self,
        model: &str,
        provider: &str,
        base: Option<&str>,
    ) -> ChatPolicy<'config> {
        self.client.metadata.chat_policy(model, provider, base)
    }

    fn parameter_mapping(
        &self,
        request: &ParameterMappingRequest<'_>,
    ) -> Result<ParameterMapping, ParameterError> {
        self.client.metadata.parameter_mapping(request)
    }
}

// The SDK deadline and the HTTP client must agree on the merged timeout, including on a retry.
fn apply_timeout(request: &RequestMap, deployment: &mut ChatDeployment) -> Result<(), CallError> {
    let stream_timeout = if model_info_id(request).is_some()
        && matches!(request.get("stream"), Some(Json::Bool(true)))
    {
        seconds(request, "stream_timeout")
    } else {
        None
    };
    let Some(value) = stream_timeout
        .or_else(|| seconds(request, "timeout"))
        .or_else(|| seconds(request, "request_timeout"))
    else {
        return Ok(());
    };
    deployment.timeout = Duration::try_from_secs_f64(value)
        .map_err(|_error| field_error("timeout", "a non-negative duration"))?;
    deployment.timeout_seconds = value;
    Ok(())
}

impl ChatTarget {
    pub(super) async fn dispatch(
        &self,
        mut request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let mut deployment = self.pick(&request)?;
        apply_timeout(&request, &mut deployment)?;
        let calls = calls_for(&self.client.calls, &mut deployment, &mut request);
        let bridge = self.client.bridge();
        let deadline = Deadline(deployment.timeout);
        let prepared = Prepared(logging);
        let mut inner = self.client.target(deployment, &bridge, &deadline, calls)?;
        inner.ports.logging = &prepared;
        inner.ports.model_metadata = self;
        let fake = Runtime {
            start: Instant::now(),
        };
        let asynchronous;
        let target: &dyn CallTarget = match self.leg {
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
}
