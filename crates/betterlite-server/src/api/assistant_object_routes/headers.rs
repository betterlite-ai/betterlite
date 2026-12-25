use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_ops::custom_headers::custom_headers;
use betterlite_server_ops::custom_headers::input::{CustomHeadersInput, KeyHeaderView};

use super::ObjectState;
use super::failure::{HandledFailure, RouteFailure};

// ProxyBaseLLMRequestProcessing.get_custom_headers as the three legacy handlers call it
pub(crate) fn success_headers(
    state: &ObjectState,
    key: Option<&UserAPIKeyAuth>,
    data: &RequestData,
    hidden: &JsonMap,
) -> Result<HeaderMap, HandledFailure> {
    let view = match key {
        Some(present) => KeyHeaderView::from_key(present)
            .map_err(|error| HandledFailure::Raised(RouteFailure::plain(error.to_string())))?,
        None => KeyHeaderView::default(),
    };
    let model_region = view.allowed_model_region.clone();
    let request_data = transcode(data)
        .map_err(|error| HandledFailure::Raised(RouteFailure::plain(error.to_string())))?;
    let input = CustomHeadersInput {
        key: view,
        // the handlers pass no call id, so the fallbacks read the hidden params then the request data
        call_id: None,
        // model_id: hidden_params.get("model_id", None) or "", with no request-data fallback here
        model_id: hidden
            .get("model_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        cache_key: hidden
            .get("cache_key")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        api_base: hidden
            .get("api_base")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        version: Some(state.version.clone()),
        model_region,
        response_cost: None,
        hidden_params: hidden.clone(),
        fastest_batch: None,
        request_data,
        timeout: None,
        logging: None,
        read_timing_from_logging: true,
        extra: Vec::new(),
    };
    Ok(custom_headers(&input, state.detailed_timing))
}
