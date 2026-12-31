use std::sync::Arc;

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_core::api::vector_store_http_write::error::HeaderMap;
use betterlite_models::decisions::Json as Field;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::router_call_contract::error::GenericError;

use super::VectorStoreRouter;
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_search_routes::Routes;
use crate::api::vector_store_routes::projection::{FailureReply, error_response};
use crate::app::inference::route_ports::vector_store::user_vector_stores;
use crate::messages_call::merge_overrides;
use crate::sse_error_frames::ErrorFields;

// route_request's api_key branch comes first and hands user_config to the router with the rest
pub(in crate::api) fn take_user_config(data: &mut Object) -> Option<JsonValue> {
    if data.contains_key("api_key") || data.contains_key("api_base") {
        return None;
    }
    let config = data.remove("user_config");
    if config.is_none() {
        merge_overrides(data);
    }
    config
}

pub(in crate::api) async fn router_for(
    state: &Routes,
    key: &UserAPIKeyAuth,
    config: Option<JsonValue>,
) -> Result<Option<Arc<dyn VectorStoreRouter>>, UserConfigRefusal> {
    match config {
        Some(document) => user_vector_stores(&state.server, document, key)
            .await
            .map(Some),
        None => Ok(state.router.as_ref().map(Arc::clone)),
    }
}

// a router failure answers as the SDK's own failure does: the status and fields its class carries, and the provider headers it kept
pub(in crate::api) fn router_failure(
    reply: &FailureReply<'_>,
    request: &Parts,
    error: &GenericError,
) -> Response {
    let mut provider = ProviderFailure::from_class(&error.class());
    let redactor = &reply.state.server.executor.redactor;
    provider.message = redactor.redact_string(&provider.message);
    let headers: Option<HeaderMap> = match error {
        GenericError::Failed(failure) => failure.response_headers.as_deref().map(|held| {
            held.0
                .iter()
                .map(|(name, value)| (name.clone(), Field::Text(value.clone())))
                .collect()
        }),
        GenericError::UnknownCallType(_) => None,
    };
    error_response(
        reply,
        request,
        &provider,
        headers.as_ref(),
        ErrorFields::new(),
    )
}
