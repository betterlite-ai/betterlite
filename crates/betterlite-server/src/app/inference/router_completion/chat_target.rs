mod default_keys;
pub(super) mod handoff;
mod picked_row;
pub(in crate::app::inference) mod sdk;
pub(crate) mod tests;

use std::slice;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::vertex_embedding_dispatch::{PinParams, Settings as VertexPins};
use betterlite_logging::logging_failure::FailureClock;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError};
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use tokio::task::JoinSet;

use self::default_keys::ManagedContext;
use self::picked_row::row_of;
use super::deadlines::record_deadline;
use super::identity::r#override;
use super::{RouterPortError, RouterSeam, attempt_exit};
use crate::app::inference::attempt_logging::AttemptLogging;
// the fine-tuning executors still stamp their attempt through this path
pub(in crate::app::inference) use crate::app::inference::attempt_logging::record_attempt;
use crate::app::inference::completion_target::targets::{Attempt, DeploymentPick, for_tools};
use crate::app::inference::completion_target::{Client, CompletionError};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::sdk_hooks::{SdkHooks, chat::GatewayContinuation};
use crate::server::chat_setup::entry::{EntrySections, RowError, RowInputs};
use crate::server::chat_setup::vertex_embedding::apply_pins;
use crate::server::error::ChatSetupError;
use crate::state::ServerState;
use crate::state::sdk_callbacks::Slot;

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
    pub(super) callbacks: Slot,
    pub(super) picker: ChatTarget,
    pub(super) failure: Arc<FailureExit>,
}

impl LoggedTarget {
    async fn attempt(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let Some(handle) = logging else {
            if model_info_id(&request).is_some() {
                return Box::pin(self.dispatch(request, None, attempt)).await;
            }
            return self.picker.invoke(request, None, attempt).await;
        };
        let runtime = Arc::clone(&self.failure.runtime);
        let clock: Arc<dyn FailureClock> = runtime;
        if model_info_id(&request).is_none() {
            return self
                .picker
                .invoke(request, Some((handle, clock)), attempt)
                .await;
        }
        Box::pin(self.logged_attempt(request, handle, attempt, clock)).await
    }

    pub(super) async fn logged_attempt(
        &self,
        mut request: RequestMap,
        handle: &LoggingHandle,
        attempt: Attempt,
        clock: Arc<dyn FailureClock>,
    ) -> Result<CallOutcome, CallError> {
        let attempts = AttemptLogging {
            exit: Arc::clone(&self.failure),
        };
        let asynchronous = matches!(self.picker.leg, Leg::Async);
        request.insert("acompletion".to_owned(), Json::Bool(asynchronous));
        record_deadline(handle, &request)?;
        let started = attempts.stamp(handle, &request, None)?;
        let outcome = Box::pin(self.dispatch(request, Some((handle, clock)), attempt)).await;
        if let Err(error) = &outcome {
            let headers = error.response_headers.as_deref();
            attempts
                .failed(handle, &error.class, headers, started)
                .await;
        }
        outcome
    }

    async fn dispatch(
        &self,
        request: RequestMap,
        log: Option<(&LoggingHandle, Arc<dyn FailureClock>)>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let (ready, arguments) = self.picker.clone().prepare(request).await?;
        let deployment = ready.pick(&arguments)?;
        if matches!(ready.leg, Leg::Blocking) {
            return sdk::dispatch(&ready, arguments, log, attempt, deployment).await;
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
        Box::pin(gateway.send(modified, attempt)).await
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
        Box::pin(self.attempt(request, logging, Attempt::Call)).await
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
        Self {
            callbacks: self.callbacks.clone(),
            picker,
            failure: Arc::clone(&self.failure),
        }
        .call(request, logging)
        .await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        Box::pin(self.attempt(request, logging, Attempt::Retry)).await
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
        log: Option<(&LoggingHandle, Arc<dyn FailureClock>)>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let (ready, arguments) = self.clone().prepare(request).await?;
        if model_info_id(&arguments).is_some() {
            let deployment = ready.pick(&arguments)?;
            sdk::dispatch(&ready, arguments, log, attempt, deployment).await
        } else {
            let logging = log.map(|(handle, _)| handle);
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
        let index = r#override::startup_index(startup, request, wanted);
        let matching = index.and_then(|slot| startup.get(slot));
        let original = index.and_then(|slot| self.rows.startup.get(slot));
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
        if let Some(id) = wanted {
            id.clone_into(&mut picked.model_id);
            sdk::apply_timeout(request, &mut picked)?;
        }
        Ok(picked)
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

fn text(fields: &JsonObject, key: &str) -> Option<String> {
    match fields.get(key) {
        Some(Json::Text(value)) => Some(value.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
