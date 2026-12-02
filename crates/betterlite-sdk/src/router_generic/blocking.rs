use std::sync::Arc;

use betterlite_models::decisions::Json;

use super::support::{argument_error, specific_deployment_name, take_argument, text_argument};
use super::{
    BLOCKING_FUNCTION, CACHING, CUSTOM_LLM_PROVIDER, ENDPOINT, MESSAGES, METADATA_KEY, MODEL,
    RouterGeneric, RouterGenericParts, SPECIFIC_DEPLOYMENT,
};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::CountKind;
use crate::router_completion::types::{Deployment, Selection};

// _generic_api_call_with_fallbacks for call types with no async form: one pass, no retries and no compaction.
pub(super) async fn generic_call_blocking(
    router: &RouterGeneric,
    call_type: &str,
    executor: Arc<dyn GenericCallExecutor>,
    mut request: RequestMap,
) -> Result<GenericOutcome, GenericError> {
    let group = text_argument(&request, MODEL)?;
    let result = blocking_call(&router.parts, call_type, &executor, &group, &mut request).await;
    match result {
        Ok(answer) => Ok(answer),
        Err(error) => {
            router
                .parts
                .completion
                .record_count(&group, CountKind::Fail);
            Err(error)
        }
    }
}

// The single pass in LiteLLM's order: update, selection, deployment update, counter, endpoint text replace, model, checks, call.
async fn blocking_call(
    parts: &RouterGenericParts,
    call_type: &str,
    executor: &Arc<dyn GenericCallExecutor>,
    group: &str,
    request: &mut RequestMap,
) -> Result<GenericOutcome, GenericError> {
    parts
        .fallbacks
        .update(group, request, METADATA_KEY)
        .map_err(|error| GenericError::from(error.class))?;
    let messages = request.get(MESSAGES).cloned().unwrap_or(Json::Null);
    let specific = take_argument::<Option<bool>>(request, SPECIFIC_DEPLOYMENT)?;
    let selection = Selection(
        group,
        &messages,
        specific_deployment_name(specific, group),
        request,
    );
    let deployment = parts
        .completion
        .parts
        .routing
        .select_sync(&selection)
        .await
        .map_err(|error| GenericError::from(error.class))?;
    blocking_selected(parts, call_type, executor, group, request, deployment).await
}

async fn blocking_selected(
    parts: &RouterGenericParts,
    call_type: &str,
    executor: &Arc<dyn GenericCallExecutor>,
    group: &str,
    request: &mut RequestMap,
    deployment: Deployment,
) -> Result<GenericOutcome, GenericError> {
    parts
        .deployments
        .update(&deployment, request, BLOCKING_FUNCTION)
        .map_err(|error| GenericError::from(error.class))?;
    let data = deployment.litellm_params.clone();
    let model_name = text_argument(&data, MODEL)?;
    parts.completion.record_count(&model_name, CountKind::Total);
    replace_endpoint(group, &model_name, request)?;
    request.insert(String::from(MODEL), Json::Text(model_name.clone()));
    blocking_execute(
        parts, call_type, executor, request, deployment, data, model_name,
    )
    .await
}

async fn blocking_execute(
    parts: &RouterGenericParts,
    call_type: &str,
    executor: &Arc<dyn GenericCallExecutor>,
    request: &RequestMap,
    deployment: Deployment,
    data: RequestMap,
    model_name: String,
) -> Result<GenericOutcome, GenericError> {
    parts
        .completion
        .parts
        .routing
        .check_sync(&deployment, request)
        .await
        .map_err(|error| GenericError::from(error.class))?;
    let provider = parts.providers.provider(&data);
    let mut args = data;
    args.insert(
        String::from(CUSTOM_LLM_PROVIDER),
        provider.map_or(Json::Null, Json::Text),
    );
    args.insert(
        String::from(CACHING),
        Json::Bool(parts.completion.settings.cache_responses),
    );
    args.extend(request.clone());
    let outcome = executor
        .call(GenericRequest {
            call_type: call_type.to_owned(),
            args,
        })
        .await?;
    parts
        .completion
        .record_count(&model_name, CountKind::Success);
    Ok(outcome)
}

// The blocking path swaps the group name in endpoint with a plain text replace, not B401's segment-aware rewrite.
fn replace_endpoint(
    group: &str,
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
    request.insert(
        String::from(ENDPOINT),
        Json::Text(endpoint.replace(group, model_name)),
    );
    Ok(())
}
