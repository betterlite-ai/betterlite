use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::genai_chat_input::GenAiInputError;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::proxy_exception::body::ProxyErrorBody;

use crate::api::llm_api_exception::response::{ErrorBody, ErrorEnvelope, failure_response};
use crate::saml_entrypoints::error::internal_error;
use crate::utility_routes::{UtilityRouteError, error_response};

// token_counter's ProxyException reaches openai_exception_handler, its HTTPExceptions and uncaught errors answer as B8598's utils routes do
pub(crate) fn count_failure(
    error: UtilityRouteError,
    include_call_id_in_error_body: bool,
) -> Response {
    match error {
        UtilityRouteError::Proxy(exception) => {
            failure_response(&exception, include_call_id_in_error_body)
        }
        raised @ (UtilityRouteError::Detail { .. }
        | UtilityRouteError::Nested { .. }
        | UtilityRouteError::Internal { .. }) => error_response(raised),
    }
}

// LiteLLM's route catches nothing the adapter raises, so Starlette logs it and answers its generic 500
pub(crate) fn translation_failure(error: &GenAiInputError) -> Response {
    tracing::error!(%error, "the countTokens contents do not translate");
    internal_error()
}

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
