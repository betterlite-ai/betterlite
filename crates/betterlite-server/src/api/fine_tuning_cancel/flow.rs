use axum::body::Body;
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::{
    MANAGED_FILE_ID_PREFIX, validate_managed_id,
};
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::request::Parts;

use self::errors::{attribute_error, invalid_request, none_hidden_error, router_missing};
use self::providers::overlay_provider;
use super::body::{self, RequestJson};
use super::ports::{CancelError, CancelJob, HookOutcome, cancel_call, caught, pre_call_error};
use super::reply;
use super::state::CancelState;
use crate::api::proxy_endpoint_support::handle_exception_on_proxy;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::pre_call::key::PreCallKey;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCallInput, PreCallOutput};

mod errors;
mod providers;

const JOB_ID: &str = "fine_tuning_job_id";
const CALL_ID: &str = "litellm_call_id";
const SELECTOR: &str = "custom_llm_provider";
const HIDDEN_UNIFIED: &str = "unified_finetuning_job_id";

// the caller the auth stage authenticated, as the hooks and the managed-id check read it
pub(super) struct Caller<'call> {
    pub(super) principal: &'call Principal,
    pub(super) auth: &'call UserAPIKeyAuth,
}

// a raised cancellation with the request data as it stood when it failed
struct Refused {
    data: JsonMap,
    error: CancelError,
}

// a step's refusal either answers directly (the body reader's own envelope) or goes through the failure path
enum Failure {
    Response(Response),
    Refused(Refused),
}

pub(super) async fn run<K>(
    state: &CancelState<K>,
    caller: &Caller<'_>,
    key: &K,
    parts: &Parts,
    body: Body,
    job_id: &str,
) -> Response
where
    K: PreCallKey,
{
    match flow(state, caller, key, parts, body, job_id).await {
        Ok(response) => response,
        Err(Failure::Response(response)) => response,
        Err(Failure::Refused(refused)) => fail(state, caller, &refused).await,
    }
}

async fn flow<K>(
    state: &CancelState<K>,
    caller: &Caller<'_>,
    key: &K,
    parts: &Parts,
    body: Body,
    job_id: &str,
) -> Result<Response, Failure>
where
    K: PreCallKey,
{
    let (mut data, request) = prepare(state, caller, key, parts, body, job_id).await?;
    let job = execute(state, caller, &mut data, &request, job_id).await?;
    finish(state, caller, &mut data, job).await
}

// the managed-id gate, B004's pre-call, then request.json() over the buffered body
async fn prepare<K>(
    state: &CancelState<K>,
    caller: &Caller<'_>,
    key: &K,
    parts: &Parts,
    body: Body,
    job_id: &str,
) -> Result<(JsonMap, RequestJson), Failure>
where
    K: PreCallKey,
{
    let data = initial_data(job_id);
    if let Err(error) = validate_managed(state, caller, job_id).await {
        return Err(Failure::Refused(Refused { data, error }));
    }
    let input = PreCallInput {
        data,
        request: parts,
        key,
        route_type: RouteType::CancelFineTuningJob,
        version: Some(state.version.as_str()),
        model: None,
        skip_guardrails: false,
    };
    let PreCallOutput { data, .. } = match state.pre_call.pre_call(input).await {
        Ok(output) => output,
        Err(error) => {
            return Err(Failure::Refused(Refused {
                data: error.data,
                error: pre_call_error(error.failure),
            }));
        }
    };
    let bytes = match read_body(body, state.limits.max_json_bytes).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            let limit = state.limits.max_json_bytes;
            return Err(Failure::Response(body_too_large_response(observed, limit)));
        }
        Err(BufferError::Unreadable(_reason)) => {
            return Err(Failure::Response(unreadable_body_response()));
        }
    };
    let request = body::request_json(parts, &bytes, &state.request_body, &state.limits)
        .map_err(Failure::Response)?;
    Ok((data, request))
}

// request_body.get("custom_llm_provider", None), then the unified-id branch or B1141's SDK
async fn execute<K>(
    state: &CancelState<K>,
    caller: &Caller<'_>,
    data: &mut JsonMap,
    request: &RequestJson,
    job_id: &str,
) -> Result<CancelJob, Failure>
where
    K: PreCallKey,
{
    let selector = match request {
        RequestJson::Object(object) => object
            .get(SELECTOR)
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        RequestJson::NonObject(kind) => {
            return Err(Failure::Refused(refused(data, attribute_error(kind))));
        }
    };
    match is_base64_encoded_unified_id(job_id, MANAGED_FILE_ID_PREFIX) {
        Some(unified_id) => resolved_cancel(state, data, &unified_id).await,
        None => sdk_cancel(state, data, selector.as_deref()).await,
    }
}

// llm_router.acancel_fine_tuning_job, which B004's executor resolves; a null job fails on ._hidden_params
async fn resolved_cancel<K>(
    state: &CancelState<K>,
    data: &JsonMap,
    unified_id: &str,
) -> Result<CancelJob, Failure>
where
    K: PreCallKey,
{
    let Some(executor) = state.resolved.as_deref() else {
        return Err(Failure::Refused(refused(data, router_missing())));
    };
    let Some(mut called) = executor
        .cancel(data, unified_id)
        .await
        .map_err(|error| Failure::Refused(refused(data, error)))?
    else {
        return Err(Failure::Refused(refused(data, none_hidden_error())));
    };
    called.hidden.insert(
        String::from(HIDDEN_UNIFIED),
        JsonValue::String(unified_id.to_owned()),
    );
    Ok(called)
}

// get_fine_tuning_provider_config's overlay, then litellm.acancel_fine_tuning_job(**data)
async fn sdk_cancel<K>(
    state: &CancelState<K>,
    data: &mut JsonMap,
    selector: Option<&str>,
) -> Result<CancelJob, Failure>
where
    K: PreCallKey,
{
    overlay_provider(state.providers.as_ref(), selector, data)
        .map_err(|error| Failure::Refused(refused(data, error)))?;
    let call = cancel_call(data).map_err(|error| Failure::Refused(refused(data, error)))?;
    let Some(called) = state
        .sdk
        .cancel(&call)
        .await
        .map_err(|error| Failure::Refused(refused(data, error)))?
    else {
        return Err(Failure::Refused(refused(data, invalid_request())));
    };
    Ok(called)
}

// the success hook, the success status, then get_custom_headers
async fn finish<K>(
    state: &CancelState<K>,
    caller: &Caller<'_>,
    data: &mut JsonMap,
    mut job: CancelJob,
) -> Result<Response, Failure>
where
    K: PreCallKey,
{
    match state.hooks.success(data, caller.auth, &job).await {
        Ok(HookOutcome::Kept) => {}
        Ok(HookOutcome::Replaced(replacement)) => job = replacement,
        Err(error) => return Err(Failure::Refused(refused(data, error))),
    }
    let call_id = data
        .get(CALL_ID)
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    state.hooks.success_status(call_id);
    let headers = reply::success_headers(state, caller.auth, &job.hidden)
        .map_err(|error| Failure::Refused(refused(data, error)))?;
    Ok(reply::success(&job.job, headers))
}

// post_call_failure_hook with the current data, then B2400's conversion of the caught exception
async fn fail<K>(state: &CancelState<K>, caller: &Caller<'_>, refused: &Refused) -> Response
where
    K: PreCallKey,
{
    state
        .hooks
        .failure(&refused.data, caller.auth, &refused.error)
        .await;
    let exception = handle_exception_on_proxy(
        caught(&refused.error),
        None,
        &*state.proxy_diagnostics.notices,
        None,
    );
    reply::exception_response(&exception)
}

async fn validate_managed<K>(
    state: &CancelState<K>,
    caller: &Caller<'_>,
    job_id: &str,
) -> Result<(), CancelError>
where
    K: PreCallKey,
{
    validate_managed_id(
        state.require_managed_files,
        Some(job_id),
        ResourceKind::FineTuningJob,
        state.managed_files.as_deref(),
        caller.principal,
    )
    .await
    .map_err(|error| CancelError::Http {
        status: error.status(),
        detail: error.to_string(),
    })
}

fn initial_data(job_id: &str) -> JsonMap {
    let mut data = JsonMap::new();
    data.insert(JOB_ID.to_owned(), JsonValue::String(job_id.to_owned()));
    data
}

fn refused(data: &JsonMap, error: CancelError) -> Refused {
    Refused {
        data: data.clone(),
        error,
    }
}
