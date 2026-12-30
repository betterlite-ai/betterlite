mod sdk;
pub(crate) mod tests;

use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_config::tls::TlsPolicyError;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_error::error::class_message;
use betterlite_error::rate_limit::{RateLimitCategory, RateLimitDimension};
use betterlite_http::proxy::pool::PoolError;
use betterlite_logging::logging_failure::{FailureClock as _, FailureReport};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::logging_state::updates::update_environment_variables;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError, Provider};
use betterlite_router::deployment_affinity::json::request_model_info;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{
    CallError, class_name, class_status, field_error, plain_error,
};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use secrecy::SecretString;
use tokio::task::JoinError;

use super::identity::{STARTUP_INDEX, position};
use crate::app::inference::completion_target::targets::{Attempt, DeploymentPick};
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
    pub(crate) leg: Leg,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum TlsOverride {
    #[error("invalid TLS policy: {0}")]
    Policy(#[from] Arc<TlsPolicyError>),
    #[error("could not initialize the TLS client: {0}")]
    Client(#[from] PoolError),
    #[error("TLS client initialization failed: {0}")]
    Task(#[from] JoinError),
}

// Embeddings reuse the deployment picker without opening a chat failure exit.
pub(super) struct LoggedTarget {
    pub(super) picker: ChatTarget,
    pub(super) failure: Arc<FailureExit>,
}

impl LoggedTarget {
    async fn attempt(
        &self,
        mut request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        if model_info_id(&request).is_none() {
            return self.picker.direct(request, logging, attempt).await;
        }
        let clock = &self.failure.runtime.clock;
        let start = clock.now();
        if let Some(handle) = logging {
            let asynchronous = Json::Bool(matches!(self.picker.leg, Leg::Async));
            request.insert("acompletion".to_owned(), asynchronous);
            record_attempt(handle, &request)?;
        }
        let outcome = self.picker.dispatch(request, logging, attempt).await;
        if let (Some(handle), Err(error)) = (logging, &outcome) {
            let mut exception = exception_facts(error);
            let provider = &mut exception.llm_provider;
            // The blocking SDK can leave the provider empty, even on a timeout before headers.
            if matches!(provider.as_deref(), None | Some("")) {
                let state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
                provider.clone_from(&state.custom_llm_provider);
            }
            let report = FailureReport {
                exception: Arc::new(exception),
                traceback: String::new(),
                start_time: Some(start),
                end_time: Some(clock.now()),
            };
            // The retry must see the cooldown before it picks a deployment and overwrites this attempt's state.
            self.failure.log_call(&handle.state, report).await;
        }
        outcome
    }
}

#[async_trait]
impl CallTarget for LoggedTarget {
    fn name(&self) -> &'static str {
        match self.picker.leg {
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

fn exception_facts(error: &CallError) -> ExceptionFacts {
    let class = &error.class;
    let metadata = class.metadata();
    let mut facts = failure_facts(class_name(class), class_message(class), class_status(class));
    facts.llm_provider = metadata.provider;
    facts.code = metadata.openai_code;
    let category_name = metadata.rate_limit_category.map(|category| match category {
        RateLimitCategory::VendorRateLimit => "vendor_rate_limit",
        RateLimitCategory::VendorBatchRateLimit => "vendor_batch_rate_limit",
        RateLimitCategory::LitellmRateLimit => "litellm_rate_limit",
        RateLimitCategory::LitellmBatchRateLimit => "litellm_batch_rate_limit",
    });
    facts.category = category_name.map(str::to_owned);
    let dimension_name = metadata.rate_limit_dimension.map(|limit| match limit {
        RateLimitDimension::Requests => "requests",
        RateLimitDimension::Tokens => "tokens",
        RateLimitDimension::ConcurrentRequests => "concurrent_requests",
        RateLimitDimension::Budget => "budget",
        RateLimitDimension::MaxIterations => "max_iterations",
    });
    facts.rate_limit_type = dimension_name.map(str::to_owned);
    facts.litellm_response_headers = error.response_headers.as_ref().map(|found| found.0.clone());
    facts
}

impl DeploymentPick for ChatTarget {
    fn client(&self) -> &Client {
        &self.client
    }

    fn pick(&self, request: &RequestMap) -> Result<ChatDeployment, CallError> {
        let wanted = model_info_id(request);
        let startup = &self.client.calls.executor.deployments;
        let matching = if request.contains_key(STARTUP_INDEX) {
            let selected = position(request).and_then(|index| startup.get(index));
            selected.filter(|row| Some(row.model_id.as_str()) == wanted)
        } else {
            wanted.and_then(|id| startup.iter().find(|row| row.model_id == id))
        };
        // The merged kwargs carry the caller's custom_llm_provider over a wildcard row's, so the expanded model resolves again.
        let team =
            request_model_info(request).and_then(|info| text(info, "team_public_model_name"));
        let mut picked = if let Some(found) = matching.filter(|row| {
            let names = [row.model_group.as_str(), row.litellm_model.as_str()];
            let wildcard = names.iter().chain(&team).any(|name| name.contains('*'));
            text(request, "custom_llm_provider").is_none() || !wildcard
        }) {
            for_attempt(found, request)
        } else {
            let mut row = row_of(request, wanted);
            let copy = self.renamed(request, &mut row.litellm_params.model);
            // An object without an id leaves generation to ChatDeployment, even when it is empty.
            if !matches!(request.get("model_info"), Some(Json::Object(_))) {
                row.model_info.id = Some(self.direct_key(request, &row.litellm_params)?);
            }
            let kwargs = copy.as_ref().unwrap_or(request);
            let failed = |error| row_error(&self.client, &row.model_name, error, wanted.is_some());
            self.rows.resolve(&row, kwargs).map_err(failed)?
        };
        if wanted.is_some() {
            sdk::apply_timeout(request, &mut picked)?;
        }
        Ok(picked)
    }
}

fn for_attempt(found: &ChatDeployment, request: &RequestMap) -> ChatDeployment {
    let mut picked = found.clone();
    if let Some(Json::Text(key)) = request.get("api_key") {
        picked.api_key = Some(SecretString::from(key.clone()));
    }
    if picked.litellm_model.contains('*')
        && let Some(Json::Text(model)) = request.get("model")
    {
        picked.litellm_model.clone_from(model);
        match &mut picked.provider {
            Provider::OpenAi { model: name } => model
                .strip_prefix("openai/")
                .unwrap_or(model)
                .clone_into(name),
            Provider::Unsupported { model: name } => {
                let prefix = name.strip_suffix(&found.litellm_model).unwrap_or_default();
                let bare = model.strip_prefix(prefix).unwrap_or(model);
                *name = format!("{prefix}{bare}");
            }
        }
    }
    picked
}

// main.py's update_environment_variables on the passed logging object, with the model_info and api_base the router wrote
pub(in crate::app::inference) fn record_attempt(
    handle: &LoggingHandle,
    request: &RequestMap,
) -> Result<(), CallError> {
    let Some(Json::Text(model)) = request.get("model") else {
        return Err(field_error("model", "a string"));
    };
    let environment = sdk::attempt_environment(model.clone(), request);
    let mut state = handle
        .state
        .lock()
        .map_err(|poisoned| CallError::from(plain_error(&poisoned.to_string())))?;
    update_environment_variables(&mut state, &environment.litellm_params, environment.update)
        .map_err(|error| CallError::from(plain_error(&error.to_string())))
}

// the picked row read back from the attempt's kwargs, which _update_kwargs_with_deployment merged its litellm_params into
fn row_of(request: &RequestMap, id: Option<&str>) -> ModelDeployment {
    let model = text(request, "model").map(str::to_owned);
    let direct_seconds = |key: &str| {
        if let (None, Some(Json::Number(value))) = (id, request.get(key)) {
            value.as_f64()
        } else {
            None
        }
    };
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
            api_base: text(request, "api_base").map(str::to_owned),
            api_key: text(request, "api_key").map(SecretString::from),
            api_version: text(request, "api_version").map(str::to_owned),
            timeout: direct_seconds("timeout"),
            stream_timeout: direct_seconds("stream_timeout"),
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo {
            id: id.map(str::to_owned),
            access_groups: Vec::new(),
        },
    }
}

// an invalid deployment raises inside litellm.acompletion, so a row that does not resolve answers resolve_with's error
fn row_error(client: &Client, model: &str, error: RowError, routed: bool) -> CallError {
    let message = error.to_string();
    if let RowError::Setup(setup) = error
        && let ChatSetupError::Deployment { source } = *setup
        && (!routed || matches!(source, DeploymentError::Resolution { .. }))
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
            Some(Json::Object(fields)) => text(fields, "model_group").map(str::to_owned),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => None,
        })
}
