use std::sync::Arc;

use betterlite_core::api::messages_options::refusal::{
    safeguard_refusal_error, safeguard_refusal_stop_details,
};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;

use super::calls::PlainAttempt;
use super::ports::{AttemptFailure, AttemptSuccess};
use super::session::resolved_session_model;
use super::support::{
    argument_error, specific_deployment_name, stamp_failure, take_argument, text_argument,
};
use super::{
    CACHING, CUSTOM_LLM_PROVIDER, ENDPOINT, GENERIC_FUNCTION, MESSAGES, MODEL,
    ORIGINAL_GENERIC_FUNCTION, PASSTHROUGH_ON_NO_DEPLOYMENT, RouterGenericParts, SESSION,
    SPECIFIC_DEPLOYMENT,
};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::CountKind;
use crate::router_completion::ports::{CallCompaction, ErrorStamps as _, SelectionFailure};
use crate::router_completion::types::{AttemptScope, Deployment, DeploymentSlot, Selection};

// One selected deployment's attempt: the group its failures count against, the deployment a stamp names, and the executor it runs.
struct DeploymentCall<'call> {
    parts: &'call RouterGenericParts,
    call_type: &'call str,
    executor: &'call Arc<dyn GenericCallExecutor>,
    group: String,
    deployment: Deployment,
    compaction: &'call dyn CallCompaction,
    scope: &'call AttemptScope,
}

// _ageneric_api_call_with_fallbacks_helper: the passthrough rule, the deployment pick and one provider call.
pub(super) async fn generic_attempt(
    plain: &PlainAttempt,
    mut request: RequestMap,
) -> Result<AttemptSuccess, AttemptFailure> {
    let parts = &plain.parts;
    let passthrough = take_argument::<bool>(&mut request, PASSTHROUGH_ON_NO_DEPLOYMENT)?;
    let group = text_argument(&request, MODEL)?;
    // the helper's signature binds original_generic_function, so it never joins the provider's arguments
    request.shift_remove(ORIGINAL_GENERIC_FUNCTION);
    let mut messages = request.get(MESSAGES).cloned().unwrap_or(Json::Null);
    let specific = take_argument::<Option<bool>>(&mut request, SPECIFIC_DEPLOYMENT)?;
    let selection = Selection(
        &group,
        &messages,
        specific_deployment_name(specific, &group),
        &request,
        plain.scope.caller.as_deref(),
        Some(plain.compaction.as_ref()),
    );
    let routing = &parts.completion.parts.routing;
    let deployment = match routing
        .select_with_input(&selection, request.get("input"))
        .await
    {
        Ok(picked) => picked.apply(&mut request, &mut messages),
        Err(failure) => {
            return failed_pick(plain, &group, request, failure, passthrough).await;
        }
    };
    let call = DeploymentCall {
        parts,
        call_type: &plain.call_type,
        executor: &plain.executor,
        group,
        deployment,
        compaction: plain.compaction.as_ref(),
        scope: &plain.scope,
    };
    attempt_selected(&call, request).await
}

// Passthrough bypasses deployment accounting, so only a failed executor increments the group's failure count.
async fn failed_pick(
    plain: &PlainAttempt,
    group: &str,
    original: RequestMap,
    failure: SelectionFailure,
    passthrough: bool,
) -> Result<AttemptSuccess, AttemptFailure> {
    let stamps = failure.retry.pre_routing;
    if !passthrough {
        let error = GenericError::from(failure.retry.error.class);
        return Err(AttemptFailure {
            error: fail_selection(&plain.parts, group, error),
            stamps,
        });
    }
    let mut request = failure.rewritten.map_or(original, |written| *written);
    // A depleted pool has passed the exclusion filter, while earlier selection errors leave its argument intact.
    if failure.retry.error.no_deployment.is_some() {
        request.shift_remove("_excluded_deployment_ids");
    }
    let answer = plain
        .executor
        .call(GenericRequest {
            call_type: plain.call_type.clone(),
            args: request,
            logging: plain.scope.logging.clone(),
            caller: plain.scope.caller.clone(),
        })
        .await;
    match answer {
        Ok(outcome) => Ok(AttemptSuccess { outcome, stamps }),
        Err(error) => Err(AttemptFailure {
            error: fail_selection(&plain.parts, group, error),
            stamps,
        }),
    }
}

// The helper after the pick: the arguments, the slot, the call, then the refusal check before the success count.
async fn attempt_selected(
    call: &DeploymentCall<'_>,
    mut request: RequestMap,
) -> Result<AttemptSuccess, AttemptFailure> {
    let stamps = call
        .parts
        .completion
        .parts
        .stamps
        .pre_routing_stamps(&request);
    let (model_name, outcome) = match run_with_deployment(call, &mut request).await {
        Ok(pair) => pair,
        Err(error) => {
            let failed = fail_attempt(call, error, &request);
            return Err(AttemptFailure {
                error: failed,
                stamps,
            });
        }
    };
    if let Some(class) = refusal_error(call, &outcome, &request) {
        let failed = fail_attempt(call, GenericError::from(class), &request);
        return Err(AttemptFailure {
            error: failed,
            stamps,
        });
    }
    call.parts
        .completion
        .record_count(&model_name, CountKind::Success);
    Ok(AttemptSuccess { outcome, stamps })
}

// The slot is held across the routing pre-call checks and the provider call, as LiteLLM's async with block does.
async fn run_with_deployment(
    call: &DeploymentCall<'_>,
    request: &mut RequestMap,
) -> Result<(String, GenericOutcome), GenericError> {
    let (model_name, args) = build_arguments(call, request).await?;
    let slot = call
        .parts
        .completion
        .parts
        .clients
        .slot(&call.deployment, request)
        .map_err(|error| GenericError::from(error.class))?;
    if let Err(error) = call
        .parts
        .completion
        .parts
        .routing
        .check(&call.deployment, request)
        .await
    {
        release_slot(slot);
        return Err(GenericError::from(error.class));
    }
    let answer = call.executor.call(GenericRequest {
        call_type: call.call_type.to_owned(),
        args,
        logging: call.scope.logging.clone(),
        caller: call.scope.caller.clone(),
    });
    let outcome = answer.await;
    release_slot(slot);
    Ok((model_name, outcome?))
}

// {**data, "caching", **kwargs, "model", **session} plus the provider only when one is known, then compaction.
async fn build_arguments(
    call: &DeploymentCall<'_>,
    request: &mut RequestMap,
) -> Result<(String, RequestMap), GenericError> {
    call.parts
        .deployments
        .update(&call.deployment, request, GENERIC_FUNCTION)
        .map_err(|error| GenericError::from(error.class))?;
    let data = call.deployment.litellm_params.clone();
    let model_name = text_argument(&data, MODEL)?;
    call.parts
        .completion
        .record_count(&model_name, CountKind::Total);
    rewrite_endpoint(call, &model_name, request)?;
    let provider = call.parts.providers.provider(&data);
    let mut args = data;
    args.insert(
        String::from(CACHING),
        Json::Bool(call.parts.completion.settings.cache_responses),
    );
    args.extend(request.clone());
    args.insert(String::from(MODEL), Json::Text(model_name.clone()));
    args.extend(resolved_session_model(request.get(SESSION), &model_name));
    if let Some(provider_name) = provider {
        args.insert(String::from(CUSTOM_LLM_PROVIDER), Json::Text(provider_name));
    }
    let compacted = call
        .compaction
        .compact(&call.deployment, args)
        .await
        .map_err(|error| GenericError::from(error.class))?;
    Ok((model_name, compacted))
}

// _add_deployment_model_to_endpoint_for_llm_passthrough_route, through B401's segment-aware rewrite.
fn rewrite_endpoint(
    call: &DeploymentCall<'_>,
    model_name: &str,
    request: &mut RequestMap,
) -> Result<(), GenericError> {
    let endpoint = match request.get(ENDPOINT) {
        None | Some(Json::Null) => return Ok(()),
        Some(Json::Text(endpoint)) => endpoint.clone(),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(argument_error(ENDPOINT, "a string"));
        }
    };
    if endpoint.is_empty() {
        return Ok(());
    }
    let rewritten = call
        .parts
        .endpoints
        .rewrite(&endpoint, &call.group, model_name, request);
    request.insert(String::from(ENDPOINT), Json::Text(rewritten));
    Ok(())
}

// _should_raise_anthropic_refusal_error: only a Json answer carries stop_details, and only the messages function can raise.
fn refusal_error(
    call: &DeploymentCall<'_>,
    outcome: &GenericOutcome,
    request: &RequestMap,
) -> Option<ErrorClass> {
    let GenericOutcome::Json(response) = outcome else {
        return None;
    };
    if !call
        .parts
        .refusal
        .raises(call.call_type, &call.group, response, request)
    {
        return None;
    }
    let details = safeguard_refusal_stop_details(response)?;
    Some(safeguard_refusal_error(&call.group, details))
}

// The helper's except: the group's fail count moves and the picked deployment's id is stamped into the failure.
fn fail_attempt(
    call: &DeploymentCall<'_>,
    error: GenericError,
    request: &RequestMap,
) -> GenericError {
    call.parts
        .completion
        .record_count(&call.group, CountKind::Fail);
    match error {
        GenericError::Failed(mut failure) => {
            let stamps = call.parts.completion.parts.stamps.as_ref();
            stamp_failure(&mut failure, &call.deployment, request, stamps);
            GenericError::Failed(failure)
        }
        GenericError::UnknownCallType(call_type) => GenericError::UnknownCallType(call_type),
    }
}

// The outer except with no deployment picked: only the group's fail count moves.
fn fail_selection(parts: &RouterGenericParts, group: &str, error: GenericError) -> GenericError {
    parts.completion.record_count(group, CountKind::Fail);
    error
}

fn release_slot(deployment_slot: Option<Box<dyn DeploymentSlot>>) {
    if let Some(slot_to_release) = deployment_slot {
        slot_to_release.release();
    }
}
