mod default_keys;
mod own_attempt;
mod sdk;
pub(crate) mod tests;

use std::slice;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::vertex_embedding_dispatch::{PinParams, Settings as VertexPins};
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError};
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use secrecy::SecretString;
use tokio::task::JoinSet;

use self::default_keys::ManagedContext;
use self::own_attempt::OwnAttempt;
use super::identity::{STARTUP_INDEX, r#override, position};
use super::{RouterPortError, RouterSeam, attempt_exit};
use crate::app::inference::attempt_logging::AttemptLogging;
// the fine-tuning executors still stamp their attempt through this path
pub(in crate::app::inference) use crate::app::inference::attempt_logging::record_attempt;
use crate::app::inference::completion_target::targets::{Attempt, DeploymentPick, for_tools};
use crate::app::inference::completion_target::{Client, CompletionError};
use crate::app::inference::failure_logging::FailureExit;
use crate::routing::router_core::strategy_state::loggers::least_busy::InputHooks;
use crate::server::chat_setup::entry::{EntrySections, RowError, RowInputs};
use crate::server::chat_setup::vertex_embedding::apply_pins;
use crate::server::error::ChatSetupError;
use crate::state::ServerState;

#[derive(Clone, Copy)]
pub(crate) enum Leg {
    Async,
    Blocking,
}

#[derive(Clone)]
pub(crate) struct ChatTarget {
    pub(crate) client: Arc<Client>,
    pub(crate) rows: Arc<RowInputs>,
    pub(crate) leg: Leg,
}

// Embeddings reuse the deployment picker without opening a chat failure exit.
pub(super) struct LoggedTarget {
    pub(super) picker: ChatTarget,
    pub(super) failure: Arc<FailureExit>,
    // Logging.pre_call runs litellm.input_callback before the provider call, where least-busy counts the attempt
    pub(super) input: Arc<InputHooks>,
    // weak, since the server holds the router calls this target sits in
    pub(super) server: Weak<ServerState>,
    pub(super) now: fn() -> SystemTime,
}

impl LoggedTarget {
    async fn attempt(
        &self,
        mut request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        if model_info_id(&request).is_none() {
            return self.picker.invoke(request, logging, attempt).await;
        }
        let attempts = AttemptLogging {
            exit: Arc::clone(&self.failure),
        };
        let own = match logging {
            Some(_) => None,
            None => OwnAttempt::open(&self.server, &request, self.now),
        };
        let live = logging.or(own.as_ref().map(|opened| &opened.handle));
        let stamped = match live {
            Some(handle) => {
                let leg = Json::Bool(matches!(self.picker.leg, Leg::Async));
                request.insert("acompletion".to_owned(), leg);
                let started = attempts.stamp(handle, &request, None)?;
                self.input.log_pre_api_call(&request);
                Some((handle, started))
            }
            None => None,
        };
        let outcome = self.picker.invoke(request, live, attempt).await;
        if let (Some((handle, started)), Err(error)) = (stamped, &outcome) {
            let headers = error.response_headers.as_deref();
            attempts
                .failed(handle, &error.class, headers, started)
                .await;
        }
        if let (Some(opened), Ok(reply)) = (&own, &outcome) {
            opened.served(reply);
        }
        outcome
    }
}

// the attempt step RouterCalls wraps its generic executors in, over a failure exit built as this router's chat attempts build theirs
pub(in crate::app::inference) fn attempt_logging(
    state: &ServerState,
    seam: &RouterSeam<'_>,
) -> Result<Arc<AttemptLogging>, RouterPortError> {
    Ok(Arc::new(AttemptLogging {
        exit: Arc::new(attempt_exit(state, seam)?),
    }))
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

    async fn call_for(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<CallOutcome, CallError> {
        let Some(picker) = for_tools(&self.picker, &request, caller)? else {
            return self.call(request, logging).await;
        };
        let failure = Arc::clone(&self.failure);
        let input = Arc::clone(&self.input);
        Self {
            picker,
            failure,
            input,
            server: Weak::clone(&self.server),
            now: self.now,
        }
        .call(request, logging)
        .await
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

    fn pick(&self, request: &RequestMap) -> Result<ChatDeployment, CallError> {
        // A chat call has already resolved its row off the runtime. Other callers only need the picker.
        if let Some(result) = &self.rows.prepared {
            return result.clone();
        }
        self.pick_with(request, None)
    }
}

impl ChatTarget {
    async fn invoke(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let (ready, arguments) = self.clone().prepare(request).await?;
        if model_info_id(&arguments).is_some() {
            sdk::dispatch(&ready, arguments, logging, attempt).await
        } else {
            sdk::direct(&ready, arguments, logging, attempt).await
        }
    }

    async fn prepare(self, request: RequestMap) -> Result<(Self, RequestMap), CallError> {
        let mut jobs = JoinSet::new();
        jobs.spawn_blocking(move || default_keys::prepare(self, request));
        let Some(Ok(ready)) = jobs.join_next().await else {
            let error = plain_error("could not resolve chat deployment");
            return Err(CallError::from(error));
        };
        ready
    }

    fn pick_with(
        &self,
        request: &RequestMap,
        context: Option<&ManagedContext<'_>>,
    ) -> Result<ChatDeployment, CallError> {
        let wanted = model_info_id(request);
        let startup = &self.client.calls.executor.deployments;
        let index = if request.contains_key(STARTUP_INDEX) {
            position(request)
        } else {
            wanted.and_then(|id| startup.iter().position(|row| row.model_id == id))
        };
        let selected = index.and_then(|slot| startup.get(slot));
        let matching = selected.filter(|row| Some(row.model_id.as_str()) == wanted);
        let original = matching.and_then(|_| self.rows.startup.get(index?));
        let declared = original.and_then(|(_, sections)| sections.custom_llm_provider.as_deref());
        let change = r#override::resolution_override(self, request, matching, declared);
        let mut picked = if let Some(found) = matching.filter(|_| change.is_none()) {
            default_keys::startup_attempt(self, found, request, original, context)?
        } else {
            let (model, arguments) = change.unzip();
            let params = arguments.as_ref().unwrap_or(request);
            let mut row = row_of(request, wanted, model);
            // An object without an id leaves generation to ChatDeployment, even when it is empty.
            if !matches!(request.get("model_info"), Some(Json::Object(_))) {
                row.model_info.id =
                    Some(sdk::direct_key(&self.client, params, &row.litellm_params)?);
            }
            let mut rebuilt =
                default_keys::resolve_row(self, &row, params, context).map_err(|error| {
                    row_error(&self.client, &row.model_name, error, wanted.is_some())
                })?;
            if let Some(found) = matching {
                r#override::apply_parameters(&mut rebuilt, found, request)?;
                let mut pins = VertexPins::default();
                pins.deployments.push(PinParams(request.clone()));
                apply_pins(slice::from_mut(&mut rebuilt), &pins);
            }
            rebuilt
        };
        if wanted.is_some() {
            sdk::apply_timeout(request, &mut picked)?;
        }
        Ok(picked)
    }
}

// the picked row read back from the attempt's kwargs, which _update_kwargs_with_deployment merged its litellm_params into
fn row_of(request: &RequestMap, id: Option<&str>, resolved: Option<String>) -> ModelDeployment {
    let model = resolved.or_else(|| text(request, "model"));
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
            api_base: text(request, "api_base"),
            api_key: text(request, "api_key").map(SecretString::from),
            api_version: text(request, "api_version"),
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
