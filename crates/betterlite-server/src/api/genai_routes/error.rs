use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::proxy_exception::body::ProxyErrorBody;

use crate::api::llm_api_exception::response::{ErrorBody, ErrorEnvelope};

// B1100's facts carry the wire type, param and code as well as the status; the code is not always the status
pub(crate) fn request_body_failure(error: &RequestBodyError) -> Response {
    let facts = error.facts();
    let body = ErrorBody {
        body: ProxyErrorBody {
            message: error.to_string(),
            error_type: facts.error_type.to_owned(),
            param: Some(facts.param.to_owned()),
            code: facts.code.to_owned(),
            provider_specific_fields: BTreeMap::new(),
        },
        litellm_call_id: None,
    };
    let status = StatusCode::from_u16(facts.status).unwrap_or(StatusCode::BAD_REQUEST);
    (status, Json(ErrorEnvelope { error: body })).into_response()
}
