use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::image_routes::ImageRouteBodyError;
use betterlite_core::api::request_destination::error::RequestDestinationError;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::{ProxyException, openai_error_type_for};
use betterlite_openai::image_edits::error::ImageEditError;
use betterlite_openai::image_generation::error::ImageGenerationSource;
use betterlite_openai::image_generation::reply::ImageReplyError;

use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::routes::chat::headers::failure_headers;
use crate::server::{ErrorBody, ErrorObject};

pub(super) fn render(
    failure: &ImageRouteFailure,
    call_id: &str,
    include_call_id: bool,
) -> Response {
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorBody {
        error: ErrorObject {
            message: failure.message.clone(),
            error_type: failure.error_type.clone(),
            param: failure.param.clone(),
            code: failure
                .code
                .clone()
                .unwrap_or_else(|| failure.status.to_string()),
            provider_specific_fields: None,
            litellm_call_id: error_body_call_id(include_call_id, Some(call_id)).map(str::to_owned),
        },
    };
    (
        status,
        failure_headers(None, None, call_id, None),
        Json(body),
    )
        .into_response()
}

// openai_error_type falls back to the status map, except litellm.RateLimitError's own throttling type
fn type_for(status: u16) -> &'static str {
    if status == 429 {
        "throttling_error"
    } else {
        openai_error_type_for(status)
    }
}

fn bounded(status: u16) -> u16 {
    if (400..=599).contains(&status) {
        status
    } else {
        500
    }
}

pub(super) fn provider_failure(status: u16, message: String) -> ImageRouteFailure {
    let bounded_status = bounded(status);
    ImageRouteFailure {
        status: bounded_status,
        error_type: Some(String::from(type_for(bounded_status))),
        param: None,
        code: None,
        message,
    }
}

pub(super) fn body_failure(error: &ImageRouteBodyError) -> ImageRouteFailure {
    match error {
        ImageRouteBodyError::Limit(limit) => {
            let fields = limit.fields();
            ImageRouteFailure {
                status: fields.status,
                error_type: Some(fields.error_type.to_owned()),
                param: Some(fields.param.to_owned()),
                code: Some(fields.code.to_owned()),
                message: limit.to_string(),
            }
        }
        ImageRouteBodyError::Decode(source) => provider_failure(500, source.to_string()),
    }
}

pub(super) fn destination_failure(error: &RequestDestinationError) -> ImageRouteFailure {
    let facts = error.facts();
    ImageRouteFailure {
        status: facts.status,
        error_type: Some(facts.error_type.to_owned()),
        param: facts.param.map(str::to_owned),
        code: Some(facts.code.to_owned()),
        message: error.to_string(),
    }
}

pub(super) fn missing_model() -> ImageRouteFailure {
    ImageRouteFailure::plain(
        400,
        Some("invalid_request_error"),
        "the request names no model and no configured default resolves one",
    )
}

pub(super) fn unknown_model(model: &str) -> ImageRouteFailure {
    ImageRouteFailure::plain(
        400,
        Some("invalid_request_error"),
        &format!("no model_list entry serves the model {model}"),
    )
}

pub(super) fn pre_call_failure(error: &PreCallError) -> ImageRouteFailure {
    match &error.failure {
        PreCallFailure::Http { status, detail } => {
            let bounded_status = bounded(*status);
            let message = detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned);
            ImageRouteFailure::plain(
                bounded_status,
                Some(openai_error_type_for(bounded_status)),
                &message,
            )
        }
        PreCallFailure::Proxy(exception) => proxy_failure(exception),
        PreCallFailure::RateLimited(limit) => provider_failure(429, limit.message.clone()),
    }
}

fn proxy_failure(exception: &ProxyException) -> ImageRouteFailure {
    let status = exception.code.parse::<u16>().ok().map_or(500, bounded);
    let carried = exception.error_type.as_str();
    let error_type = if carried.is_empty() || carried == "None" {
        openai_error_type_for(status)
    } else {
        carried
    };
    ImageRouteFailure {
        status,
        error_type: Some(error_type.to_owned()),
        param: exception.param.clone(),
        code: Some(status.to_string()),
        message: exception.message.clone(),
    }
}

pub(super) fn dispatch_failure(error: DispatchError) -> ImageRouteFailure {
    match error {
        DispatchError::Rejected {
            status,
            error_type,
            param,
            code,
            message,
        } => ImageRouteFailure {
            status,
            error_type: (!error_type.is_empty()).then_some(error_type),
            param,
            code: Some(code),
            message,
        },
        DispatchError::MissingDeployment { model_id } => unknown_model(&model_id),
        other => provider_failure(500, other.to_string()),
    }
}

pub(super) fn generation_failure(source: &ImageGenerationSource) -> ImageRouteFailure {
    source.status().code().map_or_else(
        || provider_failure(500, source.to_string()),
        |status| provider_failure(status, source.to_string()),
    )
}

pub(super) fn edit_failure(error: &ImageEditError) -> ImageRouteFailure {
    match error {
        ImageEditError::MultipleImages => provider_failure(400, error.to_string()),
        ImageEditError::OpenAi(openai) => {
            provider_failure(openai.status_code, openai.message.clone())
        }
        ImageEditError::Reply(ImageReplyError::ResponseObject { status, message }) => {
            provider_failure(*status, message.clone())
        }
        other => provider_failure(500, other.to_string()),
    }
}
