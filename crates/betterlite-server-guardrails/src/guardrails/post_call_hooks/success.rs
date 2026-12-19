use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::PipelineMode;
use futures_util::future::join_all;

use super::{PostCallServices, gate, guardrail_listed_in, model_merged_data};
use crate::guardrails::callback_caps::caps::{CallbackCapabilities, CallbackList};
use crate::guardrails::callback_caps::errors::{ProxyHookError, changes_request_flow};
use crate::guardrails::callback_caps::traits::{GuardrailCallback, GuardrailEvent, ProxyCallback};
use crate::guardrails::hook_execution::bridge::merge_metadata;
use crate::guardrails::hook_execution::execute::{
    CallContext, GuardrailHook, HookAnswer, HookCall,
};
use crate::guardrails::hook_execution::metrics::run_guardrail_with_metrics;
use crate::guardrails::pipeline_execution::PipelineCall;
use crate::guardrails::pipeline_slots::deferral::defer_post_call_pipelines;
use crate::guardrails::pipeline_slots::slots::{
    is_pending_background_response, pipeline_managed_names, post_call_pipelines,
};

// Everything one callback run reads; the gate data already carries the deployment's guardrails
struct PostCallRun<'run> {
    services: &'run PostCallServices,
    user_api_key_dict: &'run UserAPIKeyAuth,
    guardrail_data: &'run JsonMap,
    pipeline_managed: &'run BTreeSet<String>,
    call_type: CallType,
}

type ParallelRun = (JsonMap, Result<(), ProxyHookError>);

// LiteLLM's ProxyLogging.post_call_success_hook
pub async fn post_call_success_hook(
    services: &PostCallServices,
    data: &mut JsonMap,
    user_api_key_dict: &UserAPIKeyAuth,
    response: JsonValue,
    capabilities: &CallbackCapabilities,
) -> Result<JsonValue, ProxyHookError> {
    let mut answered =
        run_pipelines(services, data, user_api_key_dict, response, capabilities).await?;
    let pipeline_managed = pipeline_managed_names(data, PipelineMode::PostCall);
    let merged = model_merged_data(services, data)?;
    let (guardrails, others) = capabilities.partition_post_call();
    let run = PostCallRun {
        services,
        user_api_key_dict,
        guardrail_data: &merged,
        pipeline_managed: &pipeline_managed,
        call_type: logged_call_type(data),
    };
    run_sequential(&run, &guardrails, data, &mut answered).await?;
    run_parallel(&run, &guardrails, data, &answered).await?;
    run_other_callbacks(&others, data, user_api_key_dict, &mut answered).await?;
    Ok(answered)
}

// A background response that is still running defers its pipelines and runs none of them now
async fn run_pipelines(
    services: &PostCallServices,
    data: &mut JsonMap,
    user_api_key_dict: &UserAPIKeyAuth,
    response: JsonValue,
    capabilities: &CallbackCapabilities,
) -> Result<JsonValue, ProxyHookError> {
    if let Some((response_id, status)) = pending_background(&response) {
        let pipelines = post_call_pipelines(data);
        defer_post_call_pipelines(
            data,
            &response_id,
            &status,
            &pipelines,
            services.deferral.as_ref(),
        );
        return Ok(response);
    }
    let call_type = logged_call_type(data);
    let replacement = services
        .pipelines
        .maybe_execute_pipelines(PipelineCall {
            data,
            key: user_api_key_dict,
            call_type: HookCallType::Known(call_type),
            event_hook: PipelineMode::PostCall,
            raw_snapshot: None,
            response: Some(&response),
            callbacks: &capabilities.resolved_callbacks,
        })
        .await?;
    Ok(replacement.unwrap_or(response))
}

// LiteLLM asks the response object for its id and status; a body it can't read is not pending
fn pending_background(response: &JsonValue) -> Option<(String, String)> {
    let parsed = serde_json::from_value::<ResponsesApiResponse>(response.clone()).ok()?;
    if !is_pending_background_response(&parsed) {
        return None;
    }
    let status = parsed.status?;
    Some((parsed.id, status))
}

// getattr(data.get("litellm_logging_obj"), "call_type", None) or "acompletion"
fn logged_call_type(data: &JsonMap) -> CallType {
    let name = data
        .get("litellm_logging_obj")
        .and_then(JsonValue::as_object)
        .and_then(|logging| logging.get("call_type"))
        .and_then(JsonValue::as_str);
    name.and_then(|logged| serde_json::from_value(JsonValue::String(logged.to_owned())).ok())
        .unwrap_or(CallType::Acompletion)
}

// The partition keeps only callbacks with a guardrail; this pairs each with its guardrail
type GuardrailPair<'list> = (&'list Arc<dyn ProxyCallback>, &'list dyn GuardrailCallback);

fn guardrails_of(callbacks: &CallbackList) -> Vec<GuardrailPair<'_>> {
    callbacks
        .iter()
        .filter_map(|callback| callback.guardrail().map(|guardrail| (callback, guardrail)))
        .collect()
}

async fn run_sequential(
    run: &PostCallRun<'_>,
    callbacks: &CallbackList,
    data: &mut JsonMap,
    response: &mut JsonValue,
) -> Result<(), ProxyHookError> {
    for (callback, guardrail) in guardrails_of(callbacks) {
        if guardrail_listed_in(guardrail, run.pipeline_managed) {
            continue;
        }
        if guardrail.run_in_parallel() {
            continue;
        }
        if !gate(guardrail, GuardrailEvent::PostCall, run.guardrail_data)? {
            continue;
        }
        let call = HookCall {
            callback: callback.as_ref(),
            hook: GuardrailHook::PostCall(response.clone()),
            context: CallContext {
                user_api_key_dict: Some(run.user_api_key_dict),
                call_type: HookCallType::Known(run.call_type),
            },
        };
        if let HookAnswer::PostCall(Some(replaced)) =
            run_guardrail_with_metrics(&run.services.pipelines.hooks, call, data).await?
        {
            *response = replaced;
        }
    }
    Ok(())
}

async fn run_parallel(
    run: &PostCallRun<'_>,
    callbacks: &CallbackList,
    data: &mut JsonMap,
    response: &JsonValue,
) -> Result<(), ProxyHookError> {
    let selected: Vec<GuardrailPair<'_>> = guardrails_of(callbacks)
        .into_iter()
        .filter(|(_callback, guardrail)| {
            guardrail.run_in_parallel() && !guardrail_listed_in(*guardrail, run.pipeline_managed)
        })
        .collect();
    if selected.is_empty() {
        return Ok(());
    }
    let shared = data.clone();
    let runs = run_together(run, &selected, &shared, response).await;
    let mut raised: Vec<ProxyHookError> = Vec::new();
    for (input, outcome) in runs {
        merge_metadata(data, &shared, &input);
        if let Err(error) = outcome {
            raised.push(error);
        }
    }
    if let Some(index) = raised.iter().position(|error| !changes_request_flow(error)) {
        return Err(raised.swap_remove(index));
    }
    raised.into_iter().next().map_or(Ok(()), Err)
}

// Every parallel callback sees the sequential response and its own copy of the request data
async fn run_together(
    run: &PostCallRun<'_>,
    selected: &[GuardrailPair<'_>],
    shared: &JsonMap,
    response: &JsonValue,
) -> Vec<ParallelRun> {
    join_all(selected.iter().map(|pair| {
        let callback = pair.0;
        let guardrail = pair.1;
        let mut input = shared.clone();
        async move {
            let outcome =
                run_parallel_guardrail(run, callback.as_ref(), guardrail, &mut input, response)
                    .await;
            (input, outcome)
        }
    }))
    .await
}

async fn run_parallel_guardrail(
    run: &PostCallRun<'_>,
    callback: &dyn ProxyCallback,
    guardrail: &dyn GuardrailCallback,
    data: &mut JsonMap,
    response: &JsonValue,
) -> Result<(), ProxyHookError> {
    if !gate(guardrail, GuardrailEvent::PostCall, run.guardrail_data)? {
        return Ok(());
    }
    let call = HookCall {
        callback,
        hook: GuardrailHook::PostCall(response.clone()),
        context: CallContext {
            user_api_key_dict: Some(run.user_api_key_dict),
            call_type: HookCallType::Known(run.call_type),
        },
    };
    run_guardrail_with_metrics(&run.services.pipelines.hooks, call, data).await?;
    Ok(())
}

async fn run_other_callbacks(
    callbacks: &CallbackList,
    data: &mut JsonMap,
    user_api_key_dict: &UserAPIKeyAuth,
    response: &mut JsonValue,
) -> Result<(), ProxyHookError> {
    let mut produced = response.clone();
    for callback in callbacks
        .iter()
        .filter(|callback| callback.overrides().post_call.success)
    {
        let replaced = callback
            .post_call_success(data, Some(user_api_key_dict), produced.clone())
            .await?;
        let Some(next) = replaced else {
            continue;
        };
        produced = next;
    }
    *response = produced;
    Ok(())
}
