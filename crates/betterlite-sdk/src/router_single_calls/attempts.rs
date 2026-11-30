use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::arguments::attempt_arguments;
use super::support::{
    bind, carry_json, generic_from_router, keep_client, merge_metadata_into, retry_skip_id,
    router_from_generic, stamp_retry_skip,
};
use super::types::{Bound, CallType};
use super::{MODEL, MODEL_GROUP, RouterSingleCalls};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::CountKind;
use crate::router_completion::ports::{
    BlockingFallbacks, DeploymentClients, FallbackRuns, PreCallChecks, Routing,
};
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, Deployment, DeploymentSlot, RouterError, Selection, SyncAnswer,
    SyncAttempt,
};

// One attempt of Router._<call>: bind, pick with the call's selection, update with the deployment, count, hold the slot or run the pre-call check, then call the executor.
async fn run_attempt(
    calls: &RouterSingleCalls,
    call: CallType,
    executor: Arc<dyn GenericCallExecutor>,
    request: RequestMap,
) -> Result<GenericOutcome, GenericError> {
    let mut bound = bind(call, request).map_err(|error| generic_from_router(error, None))?;
    let deployment = choose(calls, call, &bound).await?;
    let started = start(calls, call, &deployment, &mut bound)?;
    let caching = calls.completion.settings.cache_responses;
    let arguments = attempt_arguments(&started.params, call, &bound, started.client, caching);
    let generic = GenericRequest {
        call_type: String::from(call.executor_name()),
        args: arguments,
    };
    let outcome = executor.call(generic).await;
    if let Some(held) = started.slot {
        held.release();
    }
    settle(
        calls,
        call,
        &bound,
        started.deployment_model.as_deref(),
        outcome,
    )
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
    if call.uses_sync_selection()
        && let Err(error) = PreCallChecks::check(checks, deployment)
    {
        let report = generic_from_router(error, None);
        return Err(failed(calls, call, bound, data_model.as_deref(), report));
    }
    let slot = if call.holds_slot() {
        DeploymentClients::slot(clients, deployment, &bound.request)
    } else {
        None
    };
    Ok(StartedAttempt {
        params,
        client,
        deployment_model: data_model,
        slot,
    })
}

fn settle(
    calls: &RouterSingleCalls,
    call: CallType,
    bound: &Bound,
    deployment_model: Option<&str>,
    outcome: Result<GenericOutcome, GenericError>,
) -> Result<GenericOutcome, GenericError> {
    match outcome {
        Ok(answered) => {
            bump(calls, call, bound, deployment_model, CountKind::Success);
            Ok(answered)
        }
        Err(error) => Err(failed(calls, call, bound, deployment_model, error)),
    }
}

// async_get_available_deployment or get_available_deployment, each failing into the fail bucket.
async fn choose(
    calls: &RouterSingleCalls,
    call: CallType,
    bound: &Bound,
) -> Result<Deployment, GenericError> {
    let selection = Selection(
        &bound.group,
        &bound.messages,
        bound.specific.as_deref(),
        &bound.request,
    );
    let routing = calls.completion.parts.routing.as_ref();
    let picked = if call.uses_sync_selection() {
        Routing::select_sync(routing, &selection).await
    } else {
        Routing::select(routing, &selection).await
    };
    match picked {
        Ok(deployment) => Ok(deployment),
        Err(error) => {
            let report = generic_from_router(error, None);
            Err(failed(calls, call, bound, None, report))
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
    if !call.reads_deployment_model() {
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
    let potential = if call.uses_sync_client() {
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
    let key = call.count_key().resolve(&bound.group, deployment_model);
    if let Some(name) = key {
        calls.completion.record_count(name, kind);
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
    let key = call.fail_key().resolve(&bound.group, deployment_model);
    if let Some(name) = key {
        calls.completion.record_count(name, CountKind::Fail);
    }
    let mut report = error;
    stamp_retry_skip(&mut report, &bound.request);
    report
}

// A public call's step before the fallback executor: B310's update, or the model_group merge.
fn prepare_request(
    calls: &RouterSingleCalls,
    call: CallType,
    model: &str,
    request: &mut RequestMap,
) -> Result<(), RouterError> {
    if call.updates_before_fallbacks() {
        let chains = calls.completion.parts.fallbacks.as_ref();
        return FallbackRuns::update(chains, model, request);
    }
    let defaults = JsonObject::from([(String::from(MODEL_GROUP), Json::Text(model.to_owned()))]);
    merge_metadata_into(request, &defaults)
}

pub(crate) async fn run_async_call(
    calls: &RouterSingleCalls,
    call: CallType,
    executor: Arc<dyn GenericCallExecutor>,
    model: &str,
    mut request: RequestMap,
) -> Result<AsyncAnswer, GenericError> {
    prepare_request(calls, call, model, &mut request)
        .map_err(|error| generic_from_router(error, None))?;
    let retry_skip = retry_skip_id(&request);
    let attempt: Arc<dyn AsyncAttempt> = Arc::new(AsyncExecutorAttempt {
        calls: calls.clone(),
        call,
        executor,
    });
    let run = calls.completion.fallback_run(request);
    let chains = calls.completion.parts.fallbacks.as_ref();
    let answered = FallbackRuns::run(chains, Box::new(run), attempt).await;
    answered.map_err(|error| generic_from_router(error, retry_skip))
}

pub(crate) async fn run_blocking_call(
    calls: &RouterSingleCalls,
    call: CallType,
    executor: Arc<dyn GenericCallExecutor>,
    model: &str,
    mut request: RequestMap,
) -> Result<SyncAnswer, GenericError> {
    prepare_request(calls, call, model, &mut request)
        .map_err(|error| generic_from_router(error, None))?;
    let retry_skip = retry_skip_id(&request);
    let attempt: Arc<dyn SyncAttempt> = Arc::new(SyncExecutorAttempt {
        calls: calls.clone(),
        call,
        executor,
    });
    let run = calls.completion.fallback_run(request);
    let answered = BlockingFallbacks::run(calls.blocking.as_ref(), Box::new(run), attempt).await;
    answered.map_err(|error| generic_from_router(error, retry_skip))
}

pub(crate) struct AsyncExecutorAttempt {
    pub(crate) calls: RouterSingleCalls,
    pub(crate) call: CallType,
    pub(crate) executor: Arc<dyn GenericCallExecutor>,
}

#[async_trait]
impl AsyncAttempt for AsyncExecutorAttempt {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let outcome = run_attempt(&self.calls, self.call, Arc::clone(&self.executor), request)
            .await
            .map_err(router_from_generic)?;
        let body = carry_json(self.call.executor_name(), outcome).map_err(router_from_generic)?;
        Ok(AsyncAnswer::Response(Box::new(body)))
    }
}

pub(crate) struct SyncExecutorAttempt {
    pub(crate) calls: RouterSingleCalls,
    pub(crate) call: CallType,
    pub(crate) executor: Arc<dyn GenericCallExecutor>,
}

#[async_trait]
impl SyncAttempt for SyncExecutorAttempt {
    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        let outcome = run_attempt(&self.calls, self.call, Arc::clone(&self.executor), request)
            .await
            .map_err(router_from_generic)?;
        let body = carry_json(self.call.executor_name(), outcome).map_err(router_from_generic)?;
        Ok(SyncAnswer::Response(Box::new(body)))
    }
}
