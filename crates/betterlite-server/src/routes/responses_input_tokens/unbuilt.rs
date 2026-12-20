use std::collections::BTreeMap;

use async_trait::async_trait;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Serialize;

use crate::api::responses_input_tokens::ports::{CompactCall, CompactProcessing};
use crate::pre_call::failure::PreCallFailure;

const NOT_BUILT: &str = "the acompact_responses processor is not built yet";

#[derive(Serialize)]
struct NotBuiltBody {
    detail: &'static str,
}

// B014's base_process_llm_request lands on this port; until then every compact call reports the gap
pub(super) struct UnbuiltCompact;

#[async_trait]
impl CompactProcessing for UnbuiltCompact {
    async fn process(&self, _call: CompactCall<'_>) -> Result<Response, PreCallFailure> {
        Err(PreCallFailure::Proxy(Box::new(ProxyException::new(
            ProxyExceptionInit {
                message: NOT_BUILT.to_owned(),
                error_type: ProxyErrorTypes::InternalServerError.to_string(),
                param: None,
                code: ExceptionCode::Status(500),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            },
        ))))
    }

    async fn handle_exception(
        &self,
        _failure: PreCallFailure,
        _data: &JsonMap,
        _key: &UserAPIKeyAuth,
    ) -> Response {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(NotBuiltBody { detail: NOT_BUILT }),
        )
            .into_response()
    }
}
