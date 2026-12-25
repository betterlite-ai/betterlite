use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_error::envelope::WireField;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::pre_call_deployment_hook;
use chrono::{DateTime, FixedOffset, Utc};

use super::answer::{CalledRequest, RequestLog};
use super::blocked::hook_answer;
use super::cached::{self, Lookup, StreamCache};
use super::dispatch::Dispatched;
use super::handler::{Planned, placed, projected};
use super::provider::Provider;
use crate::api::responses_read_routes::error::{failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::app::inference::response_cache::step::ResponseCacheStep;
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::pre_call::step_port::PreCallOutput;
use crate::routes::chat::call_hooks::{CallFailure, Hooked, RouteHooks};

// _process_llm_request around one create: the deferral flag, during_call_hook beside the call, then the success status
pub(super) async fn call(
    planned: Planned,
    mut prepared: PreCallOutput,
    step: Option<&ResponseCacheStep>,
) -> Result<(ResponsesResult, CalledRequest), Box<Response>> {
    let Planned {
        create: projected_call,
        provider,
        exit,
        hooks,
    } = planned;
    let (create, request, hooked_data) =
        deployment_hooked(&provider, &prepared.data, projected_call).await?;
    let streaming = create.stream == Some(true);
    let deferring = Mutex::new(prepared.logging);
    exit.defer_for_guardrails(&deferring, streaming).await;
    let lookup = Lookup {
        step,
        deployment: &provider.deployment,
        // the wrapper keys its lookup on the kwargs the pre-call hooks left
        data: hooked_data.as_ref().unwrap_or(&prepared.data),
        streaming,
    };
    let (looked, logging) = cached::look_up(lookup, deferring).await?;
    let stream_cache = looked.stream_cache();
    let call_id = logging.litellm_call_id.clone();
    let sdk = Arc::clone(&provider.sdk);
    let dispatched = Dispatched::new(provider, logging);
    let stamped = async {
        let answer = cached::create(looked, &dispatched, create, &sdk, &request).await;
        answer.map(|created| (created, Utc::now().fixed_offset()))
    };
    let result = hooks.during(&mut prepared.data, &call_id, stamped).await;
    // the request's state is back in the route's hands, shared with the exit that logs its success
    let log = dispatched.logged(exit);
    let (created, answered_at) = match result {
        Ok(answered) => answered,
        Err(CallFailure::Hook(error)) => return Err(Box::new(hook_answer(error, streaming))),
        Err(CallFailure::Call(error)) => return Err(Box::new(dispatch_failure(error, &call_id))),
    };
    let called = served(log, hooks, prepared.data, answered_at, stream_cache)?;
    Ok((created, called))
}

// litellm.aresponses' wrapper before the lookup and the send: the hooks see the request with the deployment merged, the call sends what they leave, and the lookup keys on it once they ran
async fn deployment_hooked(
    provider: &Provider,
    data: &Object,
    create: ResponsesCreateCall,
) -> Result<(ResponsesCreateCall, RequestMap, Option<Object>), Box<Response>> {
    let unreadable = |error: ResponseRewriteError| Box::new(internal(&error.to_string()));
    let mut request: RequestMap = transcode(data).map_err(unreadable)?;
    let deployment = &provider.deployment;
    request.insert(
        "model".to_owned(),
        Json::Text(deployment.litellm_model.clone()),
    );
    request.insert(
        "api_base".to_owned(),
        Json::Text(deployment.api_base.clone()),
    );
    // with no hooks the call stays the one the route projected, so an empty list sends the request unchanged
    if provider.sdk.deployment.is_empty() {
        return Ok((create, request, None));
    }
    let hooked = pre_call_deployment_hook(&provider.sdk.deployment, &request, CALL_TYPE)
        .await
        .map_err(|error| {
            let refused = ProviderFailure::status(500, error.to_string());
            Box::new(failure_response(&refused, None))
        })?;
    let fields = transcode(&hooked).map_err(unreadable)?;
    let call = projected(&fields)?;
    let hooked_data = transcode(&hooked).map_err(unreadable)?;
    Ok((placed(call, deployment), hooked, Some(hooked_data)))
}

// a served call hands the answer its success log with a stream miss's cache write, the hooks over the request data, and a cache hit's key
fn served(
    kept_log: Option<RequestLog>,
    hooks: RouteHooks,
    data: Object,
    answered_at: DateTime<FixedOffset>,
    stream_cache: StreamCache,
) -> Result<CalledRequest, Box<Response>> {
    let Some(mut log) = kept_log else {
        let kept = internal("the Responses call kept its logging state");
        return Err(Box::new(kept));
    };
    let hooked = Hooked {
        hooks,
        data,
        logging: Arc::clone(&log.state),
        answered_at,
    };
    log.cache = stream_cache.write;
    Ok(CalledRequest {
        log,
        hooked,
        headers: HeaderMap::new(),
        cache_key: stream_cache.key,
    })
}

fn dispatch_failure(error: DispatchError, call_id: &str) -> Response {
    let failure = if let DispatchError::Rejected {
        status,
        error_type,
        param,
        code,
        message,
    } = error
    {
        ProviderFailure {
            status,
            message,
            error_type: if error_type.is_empty() {
                ProviderFailure::status(status, String::new()).error_type
            } else {
                WireField::Text(error_type)
            },
            param: param.map_or(WireField::Null, WireField::Text),
            code: WireField::Text(code),
        }
    } else {
        ProviderFailure::status(500, error.to_string())
    };
    failure_response(&failure, Some(call_id))
}
