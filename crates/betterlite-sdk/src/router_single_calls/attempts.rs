use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::arguments::attempt_arguments;
use super::blocking::prepare_request;
use super::ports::PreCallChecks;
use super::support::{
    bind, carry_json, generic_from_router, keep_client, retry_skip_id, router_from_generic,
    stamp_retry_skip,
};
use super::types::{Bound, CallType, ClientKind, DeploymentModel, SelectionMode, SlotHold};
use super::{MODEL, RouterSingleCalls};
use crate::call_setup::RequestMap;
use crate::call_wrapper::state::LoggingHandle;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::CountKind;
use crate::router_completion::ports::{
    DeploymentClients, ErrorStamps, FallbackRuns, HookStamps, Routing,
};
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, AttemptScope, Deployment, DeploymentSlot, RetryFailure, RouterError,
    Selection,
};

// One attempt of Router._<call>: bind, pick with the call's selection, update with the deployment, count, hold the slot or run the pre-call check, then call the executor.
pub(crate) async fn run_attempt(
    calls: &RouterSingleCalls,
    call: CallType,
    executor: &dyn GenericCallExecutor,
    request: RequestMap,
    scope: &AttemptScope,
) -> Result<GenericOutcome, AttemptFailure> {
    let mut bound = bind(call, request).map_err(|error| generic_from_router(error, None))?;
    let deployment = choose(calls, call, &mut bound, scope).await?;
    let stamps =
        ErrorStamps::pre_routing_stamps(calls.completion.parts.stamps.as_ref(), &bound.request);
    let started = start(calls, call, &deployment, &mut bound).map_err(|error| AttemptFailure {
        error,
        stamps: stamps.clone(),
    })?;
    let caching = calls.completion.settings.cache_responses;
    let arguments = attempt_arguments(&started.params, call, &bound, started.client, caching);
    let generic = GenericRequest {
        call_type: String::from(call.executor),
        args: arguments,
        logging: scope.logging.clone(),
        caller: scope.caller.clone(),
    };
    let outcome = executor.call(generic).await;
    if let Some(held) = started.slot {
        held.release();
    }
    let model = started.deployment_model.as_deref();
    match outcome {
        Ok(answered) => {
            bump(calls, call, &bound, model, CountKind::Success);
            Ok(answered)
        }
        Err(error) => Err(AttemptFailure {
            error: failed(calls, call, &bound, model, error),
            stamps,
        }),
    }
}

// a failed attempt and the pre-routing stamps its request held, which Python's attempt shares with the fallback walk
pub(crate) struct AttemptFailure {
    pub(crate) error: GenericError,
    pub(crate) stamps: HookStamps,
}

impl From<GenericError> for AttemptFailure {
    fn from(error: GenericError) -> Self {
        Self {
            error,
            stamps: HookStamps::default(),
        }
    }
}

struct StartedAttempt {
    params: JsonObject,
    client: Json,
    deployment_model: Option<String>,
    slot: Option<Box<dyn DeploymentSlot>>,
}

// The deployment step up to the arguments: update, params, client, total, check or slot.
fn start(
    calls: &RouterSingleCalls,
    call: CallType,
    deployment: &Deployment,
    bound: &mut Bound,
) -> Result<StartedAttempt, GenericError> {
    let clients = calls.completion.parts.clients.as_ref();
    if let Err(error) = DeploymentClients::update(clients, deployment, &mut bound.request) {
        let report = generic_from_router(error, None);
        return Err(failed(calls, call, bound, None, report));
    }
    let params = deployment.litellm_params.clone();
    let data_model = deployment_model(calls, call, bound, &params)?;
    let client = take_client(calls, call, deployment, bound);
    bump(calls, call, bound, data_model.as_deref(), CountKind::Total);
    let checks = calls.checks.as_ref();
    if matches!(call.selection, SelectionMode::Sync)
        && let Err(error) = PreCallChecks::check(checks, deployment, &bound.request)
    {
        let report = generic_from_router(error, None);
        return Err(failed(calls, call, bound, data_model.as_deref(), report));
    }
    let held = if matches!(call.slot, SlotHold::Held) {
        DeploymentClients::slot(clients, deployment, &bound.request)
    } else {
        Ok(None)
    };
    let slot = held.map_err(|error| {
        let report = generic_from_router(error, None);
        failed(calls, call, bound, data_model.as_deref(), report)
    })?;
    Ok(StartedAttempt {
        params,
        client,
        deployment_model: data_model,
        slot,
    })
}

// async_get_available_deployment or get_available_deployment, each failing into the fail bucket; the async filters edit request_kwargs in place, the hook's pick and group included.
async fn choose(
    calls: &RouterSingleCalls,
    call: CallType,
    bound: &mut Bound,
    scope: &AttemptScope,
) -> Result<Deployment, AttemptFailure> {
    let selection = Selection(
        &bound.group,
        &bound.messages,
        bound.specific.as_deref(),
        &bound.request,
        scope.caller.as_deref(),
        None,
    );
    let routing = calls.completion.parts.routing.as_ref();
    let picked = if matches!(call.selection, SelectionMode::Sync) {
        Routing::select_sync(routing, &selection)
            .await
            .map_err(RetryFailure::from)
    } else {
        Routing::select_for_retry(routing, &selection)
            .await
            .map(|picked| picked.apply(&mut bound.request, &mut bound.messages))
    };
    match picked {
        Ok(deployment) => Ok(deployment),
        Err(failure) => {
            let report = generic_from_router(*failure.error, None);
            Err(AttemptFailure {
                error: failed(calls, call, bound, None, report),
                stamps: failure.pre_routing,
            })
        }
    }
}

// data["model"], which every call not keyed by the group name reads before it counts anything.
fn deployment_model(
    calls: &RouterSingleCalls,
    call: CallType,
    bound: &Bound,
    params: &JsonObject,
) -> Result<Option<String>, GenericError> {
    if matches!(call.deployment_model, DeploymentModel::Kept) {
        return Ok(None);
    }
    match params.get(MODEL) {
        Some(Json::Text(name)) => Ok(Some(name.clone())),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            let given = RouterError::from("the model value must be a string");
            let error = generic_from_router(given, None);
            Err(failed(calls, call, bound, None, error))
        }
    }
}

// _get_client or _get_async_openai_model_client, with the dynamic api_key drop.
fn take_client(
    calls: &RouterSingleCalls,
    call: CallType,
    deployment: &Deployment,
    bound: &Bound,
) -> Json {
    let clients = calls.completion.parts.clients.as_ref();
    let potential = if matches!(call.client, ClientKind::Sync) {
        DeploymentClients::sync_client(clients, deployment, &bound.request)
    } else {
        DeploymentClients::async_client(clients, deployment, &bound.request)
    };
    keep_client(potential, &bound.request)
}

fn bump(
    calls: &RouterSingleCalls,
    call: CallType,
    bound: &Bound,
    deployment_model: Option<&str>,
    kind: CountKind,
) {
    if let Some(key) = call.total.resolve(&bound.group, deployment_model) {
        calls.completion.record_count(key, kind);
    }
}

// The except arm: one fail on the call's key, then B017's retry skip id from model_info.
fn failed(
    calls: &RouterSingleCalls,
    call: CallType,
    bound: &Bound,
    deployment_model: Option<&str>,
    error: GenericError,
) -> GenericError {
    if let Some(key) = call.fail.resolve(&bound.group, deployment_model) {
        calls.completion.record_count(key, CountKind::Fail);
    }
    let mut report = error;
    stamp_retry_skip(&mut report, &bound.request);
    report
}

pub(crate) async fn run_async_call(
    calls: &RouterSingleCalls,
    call: CallType,
    model: &str,
    mut request: RequestMap,
    scope: &AttemptScope,
) -> Result<AsyncAnswer, GenericError> {
    let executor = calls.executors.executor(call.executor)?;
    prepare_request(calls, call, model, &mut request)
        .map_err(|error| generic_from_router(error, None))?;
    let retry_skip = retry_skip_id(&request);
    let attempt: Arc<dyn AsyncAttempt> = Arc::new(AsyncExecutorAttempt {
        calls: calls.clone(),
        call,
        executor,
        scope: scope.clone(),
    });
    let run = calls.completion.fallback_run(request, scope.caller.clone());
    let chains = calls.completion.parts.fallbacks.as_ref();
    let answered = FallbackRuns::run(chains, Box::new(run), attempt).await;
    answered.map_err(|error| generic_from_router(error, retry_skip))
}

pub(crate) struct AsyncExecutorAttempt {
    pub(crate) calls: RouterSingleCalls,
    pub(crate) call: CallType,
    pub(crate) executor: Arc<dyn GenericCallExecutor>,
    pub(crate) scope: AttemptScope,
}

impl AsyncExecutorAttempt {
    async fn execute(&self, request: RequestMap) -> Result<AsyncAnswer, AttemptFailure> {
        let executor = self.executor.as_ref();
        let outcome = run_attempt(&self.calls, self.call, executor, request, &self.scope).await?;
        Ok(carry_json(self.call.executor, outcome)?)
    }
}

#[async_trait]
impl AsyncAttempt for AsyncExecutorAttempt {
    fn logging(&self) -> Option<&LoggingHandle> {
        self.scope.logging.as_ref()
    }

    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let answered = self.execute(request).await;
        answered.map_err(|failure| router_from_generic(failure.error))
    }

    async fn call_for_retry(&self, request: RequestMap) -> Result<AsyncAnswer, RetryFailure> {
        self.execute(request).await.map_err(|mut failure| {
            let retry_skip_deployment_id = match &mut failure.error {
                GenericError::Failed(failed) => failed.retry_skip_deployment_id.take(),
                GenericError::UnknownCallType(_) => None,
            };
            RetryFailure {
                error: Box::new(router_from_generic(failure.error)),
                retry_skip_deployment_id,
                pre_routing: failure.stamps,
            }
        })
    }
}
