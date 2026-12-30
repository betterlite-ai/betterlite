use std::collections::BTreeMap;
use std::time::SystemTime;

use axum::Json;
use axum::http::{
    HeaderMap, HeaderValue,
    header::{CONTENT_DISPOSITION, CONTENT_TYPE},
    request::Parts,
};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_core::dispatch::{
    error::DispatchError, video_content, video_generation, video_list, video_remix, video_status,
};
use betterlite_core::operation::video_generation::Job;
use betterlite_core::operation::video_remix::VideoRemixRequest;
use betterlite_error::envelope::allowed_response_headers;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object;
use opentelemetry::{Context, context::FutureExt as _};
use uuid::Uuid;

use super::{Endpoint, Routes};
use crate::api::anthropic_messages_routes::restamp;
use crate::api::llm_api_exception::response::failure_response;
use crate::api::llm_api_exception::{FailureCall, LlmApiFailure, handle_llm_api_exception};
use crate::api::response_tail::{header_input, logging_view};
use crate::api::responses_read_routes::error::pre_call_failure;
use crate::api::vector_file_routes::failure::internal_error;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::messages_call::steps::mock_params_disallowed;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::pre_call::{failure::PreCallError, route_type::RouteType};
use crate::pre_call_step::step::HookLog;
use crate::state::ServerState;

pub(crate) async fn run(
    routes: &Routes,
    request: &Parts,
    key: &UserAPIKeyAuth,
    data: Object,
    (route, id, uploads): (Endpoint, &str, Vec<VideoUpload>),
) -> Response {
    // Capture the public name before pre-call defaults and deployment routing change it.
    let requested = requested_model(request, &data);
    let (prepared, headers) = match prepare_call(routes, request, key, data, route).await {
        Ok(call) => call,
        Err(response) => return *response,
    };
    let context = CallContext::start(CallInputs {
        now: || SystemTime::from(routes.server.virtual_key_auth.clock.now()),
        id: || Uuid::parse_str(&prepared.logging.litellm_call_id).unwrap_or_default(),
        deadline: None,
        privacy: false,
    });
    let mut job = match (routes.bind)(prepared, key) {
        Ok(bound) => bound,
        Err(response) => return *response,
    };
    job.uploads = uploads;
    let call = match route {
        Endpoint::Content => match video_content::execute_with_headers(job, &context).await {
            Ok(bytes) => match download(id, bytes) {
                Ok(response) => return response,
                Err(error) => return failure(routes, &headers, &BTreeMap::new(), error),
            },
            Err(rejection) => {
                let rejected = *rejection;
                let error = rejected.error;
                let provider_headers = rejected.headers;
                return failure(routes, &headers, &provider_headers, error);
            }
        },
        Endpoint::Remix => None,
        Endpoint::Call(call) => Some(call),
    };
    match restamped(call, job, &context, requested.as_deref()).await {
        Ok(result) => (headers, Json(result)).into_response(),
        Err(error) => failure(routes, &headers, &BTreeMap::new(), error),
    }
}
fn requested_model(request: &Parts, data: &Object) -> Option<String> {
    request
        .extensions
        .get::<Markers>()
        .and_then(|markers| markers.client_model.as_deref())
        .or_else(|| data.get("model").and_then(JsonValue::as_str))
        .map(str::to_owned)
}
const fn route_type(route: Endpoint) -> RouteType {
    match route {
        Endpoint::Content => RouteType::VideoContent,
        Endpoint::Remix => RouteType::VideoRemix,
        Endpoint::Call(Job::Generation) => RouteType::VideoGeneration,
        Endpoint::Call(Job::List) => RouteType::VideoList,
        Endpoint::Call(Job::Status) => RouteType::VideoStatus,
    }
}

// The remix route has no call of its own; every JSON reply gets the public model name back
async fn restamped(
    call: Option<Job>,
    job: VideoRemixRequest,
    context: &CallContext<'_>,
    requested: Option<&str>,
) -> Result<JsonValue, DispatchError> {
    let metadata = ["metadata", "litellm_metadata"]
        .into_iter()
        .filter_map(|key| job.fields.get_key_value(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut result = match call {
        None => video_remix::execute(job, context).await?,
        Some(Job::Generation) => video_generation::execute(job, context).await?,
        Some(Job::List) => video_list::execute(job, context).await?,
        Some(Job::Status) => video_status::execute(job, context).await?,
    };
    if let Some(body) = result.as_object_mut() {
        restamp::override_model(body, &Object::new(), &metadata, requested);
    }
    Ok(result)
}

async fn prepare_call(
    routes: &Routes,
    request: &Parts,
    key: &UserAPIKeyAuth,
    data: Object,
    route: Endpoint,
) -> Result<(PreCallOutput, HeaderMap), Box<Response>> {
    let input = PreCallInput {
        data,
        request,
        key,
        route_type: route_type(route),
        model: None,
        version: Some(env!("CARGO_PKG_VERSION")),
        skip_guardrails: false,
    };
    let prepared = run_step(routes, input, route).await?;
    let headers = headers(routes, key, &prepared).ok_or_else(|| Box::new(internal_error()))?;
    let reject = |message| {
        Box::new(failure(
            routes,
            &headers,
            &BTreeMap::new(),
            invalid(message, None),
        ))
    };
    let allowed = routes.server.config.sections.mock_testing_params.allowed;
    mock_params_disallowed(&prepared.data, allowed).map_err(|error| reject(error.to_string()))?;
    if prepared
        .data
        .get("api_base")
        .is_some_and(|base| !base.is_null())
    {
        return Err(reject(
            "video api_base must come from the deployment".to_owned(),
        ));
    }
    Ok((prepared, headers))
}

async fn run_step(
    routes: &Routes,
    input: PreCallInput<'_, UserAPIKeyAuth>,
    endpoint: Endpoint,
) -> Result<PreCallOutput, Box<Response>> {
    let key = input.key;
    let mut parts = input.request.clone();
    let mut context = Context::current();
    if matches!(endpoint, Endpoint::Remix | Endpoint::Call(Job::Generation)) {
        let slot = HookLog::default();
        parts.extensions.insert(slot.clone());
        context = context.with_value(slot);
    }
    match routes
        .step
        .pre_call(PreCallInput {
            request: &parts,
            ..input
        })
        .with_context(context)
        .await
    {
        Ok(prepared) => Ok(prepared),
        Err(error) => match endpoint {
            Endpoint::Remix | Endpoint::Call(Job::Generation) => {
                Err(Box::new(step_failure(&routes.server, key, error).await))
            }
            Endpoint::Content | Endpoint::Call(Job::List | Job::Status) => {
                Err(Box::new(pre_call_failure(error)))
            }
        },
    }
}

async fn step_failure(server: &ServerState, key: &UserAPIKeyAuth, error: PreCallError) -> Response {
    let sections = &server.config.sections;
    let call_id = error.data.get("litellm_call_id").cloned();
    let call = FailureCall {
        key,
        data: error.data,
        call_id: call_id.as_ref().and_then(JsonValue::as_str),
        model_id: None,
        version: Some(env!("CARGO_PKG_VERSION")),
        redactor: &server.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: sections.detailed_timing,
        logging: None,
    };
    let answer = handle_llm_api_exception(
        LlmApiFailure::from(error.failure),
        call,
        &server.shared.proxy_logging,
    )
    .await;
    answer.response(sections.error_body_call_id.include_call_id_in_error_body)
}

fn headers(routes: &Routes, key: &UserAPIKeyAuth, prepared: &PreCallOutput) -> Option<HeaderMap> {
    let (logging, request) = logging_view(prepared).ok()?;
    let mut input = header_input(
        KeyHeaderView::from_key(key).ok()?,
        Some(&prepared.logging.litellm_call_id),
        &Object::new(),
        &request,
        None,
    );
    input.version = Some(env!("CARGO_PKG_VERSION").to_owned());
    input.logging = Some(logging);
    Some(custom_headers(
        &input,
        routes.server.config.sections.detailed_timing,
    ))
}

fn invalid(message: String, param: Option<String>) -> DispatchError {
    DispatchError::Rejected {
        status: 400,
        error_type: "invalid_request_error".to_owned(),
        param,
        code: "400".to_owned(),
        message,
    }
}

fn download(id: &str, bytes: Vec<u8>) -> Result<Response, DispatchError> {
    let disposition = HeaderValue::from_str(&format!("attachment; filename=video_{id}.mp4"))
        .map_err(|error| invalid(error.to_string(), Some("video_id".to_owned())))?;
    Ok((
        [
            (CONTENT_TYPE, HeaderValue::from_static("video/mp4")),
            (CONTENT_DISPOSITION, disposition),
        ],
        bytes,
    )
        .into_response())
}

fn failure(
    routes: &Routes,
    headers: &HeaderMap,
    provider_headers: &BTreeMap<String, String>,
    error: DispatchError,
) -> Response {
    let DispatchError::Rejected {
        status,
        error_type,
        param,
        message,
        ..
    } = error
    else {
        return internal_error();
    };
    let error_body = &routes.server.config.sections.error_body_call_id;
    let mut merged = allowed_response_headers(&BTreeMap::new(), provider_headers);
    merged.extend(lowercased_headers(headers));
    let exception = ProxyException::new(ProxyExceptionInit {
        message: routes.server.executor.redactor.redact_string(&message),
        error_type,
        param,
        code: ExceptionCode::Status(i64::from(status)),
        headers: merged,
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    failure_response(&exception, error_body.include_call_id_in_error_body)
}
