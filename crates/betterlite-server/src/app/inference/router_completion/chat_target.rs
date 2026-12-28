pub(crate) mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_error::error::class_message;
use betterlite_logging::logging_failure::{FailureClock as _, FailureReport};
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::updates::update_environment_variables;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_setup::function_setup::environment::setup_environment;
use betterlite_sdk::call_wrapper::error::{
    CallError, class_name, class_status, field_error, plain_error,
};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_request::ports::{ModelMetadata as _, ProviderLookup};
use secrecy::SecretString;

use crate::app::inference::completion_target::targets::{
    Attempt, CallKind, DeploymentPick, call_target,
};
use crate::app::inference::completion_target::{Client, CompletionError};
use crate::app::inference::failure_logging::FailureExit;
use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::server::error::ChatSetupError;

// acompletion's async attempt or completion's blocking one; both legs share the target's lookup and state step
#[derive(Clone, Copy)]
pub(crate) enum Leg {
    Async,
    Blocking,
}

// Router._acompletion's litellm.acompletion: the deployment the router picked, called through the gateway's one ChatCalls
pub(crate) struct ChatTarget {
    pub(crate) client: Arc<Client>,
    pub(crate) rows: Arc<RowInputs>,
    pub(crate) failure: Arc<FailureExit>,
    pub(crate) leg: Leg,
}

impl ChatTarget {
    async fn attempt(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let kind = match (self.leg, attempt) {
            (Leg::Async, Attempt::Call) => CallKind::AsyncCall,
            (Leg::Async, Attempt::Retry) => CallKind::AsyncRetry,
            (Leg::Blocking, Attempt::Call) => CallKind::BlockingCall,
            (Leg::Blocking, Attempt::Retry) => CallKind::BlockingRetry,
        };
        let clock = &self.failure.runtime.clock;
        let start = clock.now();
        if let Some(handle) = logging {
            record_attempt(handle, &request)?;
        }
        let outcome = call_target(self, request, logging, kind).await;
        if let (Some(handle), Err(error)) = (logging, &outcome) {
            let end = clock.now();
            let mut exception = failure_facts(
                class_name(&error.class),
                class_message(&error.class),
                class_status(&error.class),
            );
            exception.litellm_response_headers = error
                .response_headers
                .as_ref()
                .map(|headers| headers.0.clone());
            let report = FailureReport {
                exception: Arc::new(exception),
                traceback: String::new(),
                start_time: Some(start),
                end_time: Some(end),
            };
            // The retry must see the cooldown before it picks a deployment and overwrites this attempt's state.
            self.failure.log_call(&handle.state, report).await;
        }
        outcome
    }
}

#[async_trait]
impl CallTarget for ChatTarget {
    fn name(&self) -> &'static str {
        match self.leg {
            Leg::Async => "acompletion",
            Leg::Blocking => "completion",
        }
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.attempt(request, logging, Attempt::Call).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.attempt(request, logging, Attempt::Retry).await
    }
}

impl DeploymentPick for ChatTarget {
    fn client(&self) -> &Client {
        &self.client
    }

    // a config row keeps its startup deployment and client by model_info.id; a row the router gained later resolves here
    fn pick(&self, request: &RequestMap) -> Result<ChatDeployment, CallError> {
        let info = match request.get("model_info") {
            Some(Json::Object(info)) => Some(info),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => None,
        };
        let wanted = info.and_then(|fields| fields.get("id"));
        let startup = self.client.calls.executor.deployments.iter().find(
            |deployment| matches!(wanted, Some(Json::Text(id)) if *id == deployment.model_id),
        );
        if let Some(found) = startup {
            return Ok(found.clone());
        }
        let no_info = JsonObject::new();
        let mut row = row_of(request, info.unwrap_or(&no_info));
        // no model_info is litellm.acompletion called without the router, which B5656 keys by the SDK's resolved name
        if info.is_none() {
            row.model_info.id = Some(direct_key(&self.client, request, &row.litellm_params)?);
        }
        self.rows
            .resolve(&row, request)
            .map_err(|error| row_error(&self.client, &row.model_name, error))
    }
}

// the model get_llm_provider gives the call's own model and credentials, the name the SDK dispatch looks its deployment up by
fn direct_key(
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
    let resolved = client
        .metadata
        .resolve_provider(&lookup)
        .map_err(|error| client.deployment_error(lookup.model, CompletionError::Resolve(error)))?;
    Ok(resolved.model)
}

// main.py's update_environment_variables on the passed logging object, with the model_info and api_base the router wrote
pub(in crate::app::inference) fn record_attempt(
    handle: &LoggingHandle,
    request: &RequestMap,
) -> Result<(), CallError> {
    let Some(Json::Text(model)) = request.get("model") else {
        return Err(field_error("model", "a string"));
    };
    let mut environment = setup_environment(model.clone(), request);
    for key in ["model_info", "api_base"] {
        if let Some(value) = request.get(key) {
            environment
                .litellm_params
                .insert(key.to_owned(), value.clone());
        }
    }
    let mut state = handle
        .state
        .lock()
        .map_err(|poisoned| CallError::from(plain_error(&poisoned.to_string())))?;
    update_environment_variables(&mut state, &environment.litellm_params, environment.update)
        .map_err(|error| CallError::from(plain_error(&error.to_string())))
}

// the picked row read back from the attempt's kwargs, which _update_kwargs_with_deployment merged its litellm_params into
fn row_of(request: &RequestMap, info: &JsonObject) -> ModelDeployment {
    let model = text(request, "model");
    let model_name = model_group(request)
        .or_else(|| model.clone())
        .unwrap_or_default();
    let ssl_verify = match request.get("ssl_verify") {
        Some(Json::Bool(flag)) => Some(*flag),
        Some(Json::Null | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    ModelDeployment {
        model_name,
        litellm_params: LiteLlmParams {
            ssl_verify,
            model,
            api_base: text(request, "api_base"),
            api_key: text(request, "api_key").map(SecretString::from),
            api_version: text(request, "api_version"),
            timeout: seconds(request, "timeout"),
            stream_timeout: seconds(request, "stream_timeout"),
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo {
            id: text(info, "id"),
            access_groups: Vec::new(),
        },
    }
}

// an invalid deployment raises inside litellm.acompletion, so a row that does not resolve answers resolve_with's error
fn row_error(client: &Client, model: &str, error: RowError) -> CallError {
    let message = error.to_string();
    if let RowError::Setup(setup) = error
        && let ChatSetupError::Deployment { source } = *setup
    {
        return client.deployment_error(model, CompletionError::Deployment(source));
    }
    CallError::from(plain_error(&message))
}

// _update_kwargs_with_deployment writes the group under metadata, or litellm_metadata for the newer call types
fn model_group(request: &RequestMap) -> Option<String> {
    ["metadata", "litellm_metadata"]
        .into_iter()
        .find_map(|key| match request.get(key) {
            Some(Json::Object(fields)) => text(fields, "model_group"),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => None,
        })
}

fn text(fields: &JsonObject, key: &str) -> Option<String> {
    match fields.get(key) {
        Some(Json::Text(value)) => Some(value.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn seconds(fields: &JsonObject, key: &str) -> Option<f64> {
    match fields.get(key) {
        Some(Json::Number(number)) => number.as_f64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
