use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;

use crate::chat_stream_fallback::adoption::PreparedHidden;

// One item a Responses stream yields: the event and the hidden params the wrapper merges into it, when it carries any.
#[derive(Debug, Clone)]
pub struct StreamItem {
    pub event: ResponsesAPIStreamingResponse,
    pub hidden: Option<JsonObject>,
}

// What the wrapper hands its caller: an event, or the whole response a non-streaming fallback returned.
#[derive(Debug, Clone)]
pub enum Streamed {
    // boxed to satisfy the denied clippy::large_enum_variant lint
    Event(Box<StreamItem>),
    Response(Box<ResponsesApiResponse>),
}

// FallbackResponsesStreamWrapper.adopt_fallback_headers: a replacement, never a merge with the failed attempt's map.
#[must_use]
pub(super) fn adopted_hidden(prepared: &PreparedHidden) -> JsonObject {
    let mut hidden = prepared.hidden.clone();
    hidden.insert(
        "additional_headers".to_owned(),
        Json::Object(prepared.headers.clone()),
    );
    hidden
}

// _apply_fallback_hidden_params_to_item: an item without its own hidden map is left alone, and the fallback's values win.
pub fn apply_to_item(item: &mut StreamItem, prepared: &PreparedHidden) {
    let Some(item_hidden) = item.hidden.as_ref() else {
        return;
    };
    let item_map = item_headers(item_hidden);
    let mut merged = item_hidden.clone();
    for (key, value) in &prepared.hidden {
        merged.insert(key.clone(), value.clone());
    }
    let mut headers = item_map;
    for (key, value) in &prepared.headers {
        headers.insert(key.clone(), value.clone());
    }
    merged.insert("additional_headers".to_owned(), Json::Object(headers));
    item.hidden = Some(merged);
}

// A non-dict additional_headers leaves the item with an empty map under the fallback's own headers.
fn item_headers(item_hidden: &JsonObject) -> AdditionalHeaders {
    match item_hidden.get("additional_headers") {
        Some(Json::Object(headers)) => headers.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            AdditionalHeaders::new()
        }
    }
}
