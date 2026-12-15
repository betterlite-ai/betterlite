use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_enqueued_reserve::response::BatchResponseView;
use betterlite_core::api::request_destination::RequestData;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::batches::records::BatchStatus;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::token_estimation::output_cap::CapEndpoint;
use betterlite_rate_limit::usage_resolution::Usage;

use crate::proxy_logging::adapters::limiter::error::ConvertError;

const HIDDEN_PARAMS: &str = "_hidden_params";
const ADDITIONAL_HEADERS: &str = "additional_headers";
const BATCH_OBJECT: &str = "batch";

pub fn read_request_data(data: &JsonMap) -> Result<RequestData, ConvertError> {
    serde_json::from_value::<RequestData>(JsonValue::Object(data.clone()))
        .map_err(ConvertError::Read)
}

pub fn write_request_data(request: &RequestData, data: &mut JsonMap) -> Result<(), ConvertError> {
    let encoded = serde_json::to_value(request).map_err(ConvertError::Write)?;
    let JsonValue::Object(fields) = encoded else {
        return Err(ConvertError::Shape);
    };
    *data = fields;
    Ok(())
}

#[must_use]
pub const fn cap_endpoint(endpoint: EndpointType) -> CapEndpoint {
    match endpoint {
        EndpointType::Decisions => CapEndpoint::Decisions,
        EndpointType::VertexAi
        | EndpointType::Gemini
        | EndpointType::Anthropic
        | EndpointType::OpenAi
        | EndpointType::Tinyfish
        | EndpointType::Generic => CapEndpoint::Generic,
    }
}

#[must_use]
pub fn data_field_usage(data: &JsonMap, field: &str) -> Option<Usage> {
    let Some(value) = data.get(field) else {
        return None;
    };
    usage_from_value(value)
}

#[must_use]
pub fn decision_usage(value: Option<&Json>) -> Option<Usage> {
    let value = value?;
    serde_json::to_value(value)
        .ok()
        .and_then(|encoded| usage_from_value(&encoded))
}

#[must_use]
pub fn response_usage(response: Option<&Json>) -> Option<Usage> {
    let Json::Object(fields) = response? else {
        return None;
    };
    let Some(Json::Object(usage)) = fields.get("usage") else {
        return None;
    };
    serde_json::to_value(Json::Object(usage.clone()))
        .ok()
        .and_then(|encoded| usage_from_value(&encoded))
}

fn usage_from_value(value: &JsonValue) -> Option<Usage> {
    let JsonValue::Object(_) = value else {
        return None;
    };
    serde_json::from_value(value.clone()).ok()
}

// LiteLLM's batch_response_view: a dict needs id and status strings and object "batch"
#[must_use]
pub fn batch_response_view(response: &JsonValue) -> Option<BatchResponseView> {
    let JsonValue::Object(fields) = response else {
        return None;
    };
    if fields.get("object").and_then(JsonValue::as_str) != Some(BATCH_OBJECT) {
        return None;
    }
    let id = fields.get("id").and_then(JsonValue::as_str)?;
    let status = fields.get("status").and_then(JsonValue::as_str)?;
    let lowered = status.to_ascii_lowercase();
    let parsed = if lowered == "complete" {
        BatchStatus::Completed
    } else {
        serde_json::from_value::<BatchStatus>(JsonValue::String(lowered))
            .unwrap_or(BatchStatus::Validating)
    };
    Some(BatchResponseView {
        id: id.to_owned(),
        status: parsed,
    })
}

#[must_use]
pub fn response_has_hidden_params(response: &JsonValue) -> bool {
    let JsonValue::Object(fields) = response else {
        return false;
    };
    fields.contains_key(HIDDEN_PARAMS)
}

// ensure_response_additional_headers: create the hidden params and headers objects when they are missing
pub fn hidden_additional_headers(response: &mut JsonValue) -> AdditionalHeaders {
    let JsonValue::Object(fields) = response else {
        return AdditionalHeaders::new();
    };
    let hidden = fields
        .entry(HIDDEN_PARAMS.to_owned())
        .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    if !hidden.is_object() {
        *hidden = JsonValue::Object(JsonMap::new());
    }
    let JsonValue::Object(hidden_fields) = hidden else {
        return AdditionalHeaders::new();
    };
    let Some(JsonValue::Object(existing)) = hidden_fields.get(ADDITIONAL_HEADERS) else {
        let _replaced = hidden_fields.insert(
            ADDITIONAL_HEADERS.to_owned(),
            JsonValue::Object(JsonMap::new()),
        );
        return AdditionalHeaders::new();
    };
    serde_json::from_value::<AdditionalHeaders>(JsonValue::Object(existing.clone()))
        .unwrap_or_default()
}

pub fn write_hidden_headers(
    response: &mut JsonValue,
    headers: &AdditionalHeaders,
) -> Result<(), ConvertError> {
    let JsonValue::Object(fields) = response else {
        return Ok(());
    };
    let Some(JsonValue::Object(hidden)) = fields.get_mut(HIDDEN_PARAMS) else {
        return Ok(());
    };
    let encoded = serde_json::to_value(headers).map_err(ConvertError::Write)?;
    let JsonValue::Object(map) = encoded else {
        return Ok(());
    };
    let _replaced = hidden.insert(ADDITIONAL_HEADERS.to_owned(), JsonValue::Object(map));
    Ok(())
}
