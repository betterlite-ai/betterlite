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
use betterlite_core::operation::video_content::VideoContentRequest;
use betterlite_core::operation::video_generation::Job;
use betterlite_error::envelope::{allowed_response_headers, is_unsafe_header_name};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object;
use futures_util::FutureExt as _;
use uuid::Uuid;

use super::{Endpoint, Routes};
use crate::api::anthropic_messages_routes::restamp;
use crate::api::llm_api_exception::response::failure_response;
use crate::api::llm_api_exception::{FailureCall, LlmApiFailure, handle_llm_api_exception};
use crate::api::response_tail::{finish_body, header_cost, header_input, logging_view};
use crate::api::responses_read_routes::error::pre_call_failure;
use crate::api::vector_file_routes::failure::internal_error;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::messages_call::steps::mock_params_disallowed;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::pre_call::{failure::PreCallError, route_type::RouteType};
use crate::state::ServerState;

pub(crate) async fn run(
    routes: &Routes,
    request: &Parts,
    key: &UserAPIKeyAuth,
    request_data: Object,
    (route, id, uploads): (Endpoint, &str, Vec<VideoUpload>),
) -> Response {
    // Capture the public name before pre-call defaults and deployment routing change it.
    let requested = requested_model(request, &request_data);
    let (prepared, template) = match prepare_call(routes, request, key, request_data, route).await {
        Ok(call) => call,
        Err(response) => return *response,
    };
    let context = CallContext::start(CallInputs {
        now: || SystemTime::from(routes.server.virtual_key_auth.clock.now()),
        id: || Uuid::parse_str(&prepared.logging.litellm_call_id).unwrap_or_default(),
        deadline: None,
        privacy: false,
    });
    let data = prepared.data.clone();
    let headers = custom_headers(&template, routes.server.config.sections.detailed_timing);
    let mut job = match (routes.bind)(prepared, key) {
        Ok(bound) => bound,
        Err(response) => return *response,
    };
    job.uploads = uploads;
    let reply = match route {
        Endpoint::Content => return download(routes, &headers, id, job, &context).await,
        Endpoint::Remix => video_remix::execute(job, &context).await,
        Endpoint::Call(Job::Generation) => video_generation::execute(job, &context).await,
        Endpoint::Call(Job::List) => video_list::execute(job, &context).await,
        Endpoint::Call(Job::Status) => video_status::execute(job, &context).await,
    };
    match reply {
        Ok(result) => finish_json(routes, template, result, &data, requested.as_deref()),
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

fn finish_json(
    routes: &Routes,
    mut input: CustomHeadersInput,
    mut result: JsonValue,
    data: &Object,
    requested: Option<&str>,
) -> Response {
    if let Some(body) = result.as_object_mut() {
        let hidden = match body.remove("_hidden_params") {
            Some(JsonValue::Object(fields)) => fields,
            Some(_) | None => Object::new(),
        };
        restamp::override_model(body, &hidden, data, requested);
        finish_body(body, data);
        let mut updated = header_input(
            input.key,
            input.call_id.as_deref(),
            &hidden,
            &input.request_data,
            header_cost(&hidden, data),
        );
        updated.version = input.version;
        updated.logging = input.logging;
        updated
            .extra
            .retain(|(name, _)| !is_unsafe_header_name(name));
        input = updated;
    }
    let headers = custom_headers(&input, routes.server.config.sections.detailed_timing);
    (headers, Json(result)).into_response()
}

async fn prepare_call(
    routes: &Routes,
    request: &Parts,
    key: &UserAPIKeyAuth,
    data: Object,
    route: Endpoint,
) -> Result<(PreCallOutput, CustomHeadersInput), Box<Response>> {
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
    let template = header_template(key, &prepared).ok_or_else(|| Box::new(internal_error()))?;
    let reject = |message| {
        let timing = routes.server.config.sections.detailed_timing;
        let headers = custom_headers(&template, timing);
        let error = invalid(message, None);
        Box::new(failure(routes, &headers, &BTreeMap::new(), error))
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
    Ok((prepared, template))
}

async fn run_step(
    routes: &Routes,
    input: PreCallInput<'_, UserAPIKeyAuth>,
    endpoint: Endpoint,
) -> Result<PreCallOutput, Box<Response>> {
    let key = input.key;
    match routes.step.pre_call(input).await {
        Ok(prepared) => Ok(prepared),
        Err(error) => match endpoint {
            Endpoint::Remix | Endpoint::Call(Job::Generation) => {
                // Keep the exception handler's future out of the video handlers' state machines.
                let response = step_failure(&routes.server, key, error).boxed().await;
                Err(Box::new(response))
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

fn header_template(key: &UserAPIKeyAuth, prepared: &PreCallOutput) -> Option<CustomHeadersInput> {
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
    Some(input)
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

async fn download(
    routes: &Routes,
    headers: &HeaderMap,
    id: &str,
    job: VideoContentRequest,
    context: &CallContext<'_>,
) -> Response {
    let bytes = match video_content::execute_with_headers(job, context).await {
        Ok(bytes) => bytes,
        Err(rejection) => {
            let rejected = *rejection;
            return failure(routes, headers, &rejected.headers, rejected.error);
        }
    };
    let disposition = match HeaderValue::from_str(&format!("attachment; filename=video_{id}.mp4")) {
        Ok(value) => value,
        Err(error) => {
            let invalid_id = invalid(error.to_string(), Some("video_id".to_owned()));
            return failure(routes, headers, &BTreeMap::new(), invalid_id);
        }
    };
    (
        [
            (CONTENT_TYPE, HeaderValue::from_static("video/mp4")),
            (CONTENT_DISPOSITION, disposition),
        ],
        bytes,
    )
        .into_response()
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
