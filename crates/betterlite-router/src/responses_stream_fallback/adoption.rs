use crate::chat_stream_fallback::adoption::PreparedHidden;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
#[derive(Debug, Clone)]
pub struct StreamItem {
    pub event: ResponsesAPIStreamingResponse,
    pub hidden: Option<JsonObject>,
}
#[derive(Debug, Clone)]
pub enum Streamed {
    Event(Box<StreamItem>),
    Response(Box<ResponsesApiResponse>),
}
#[must_use]
pub(super) fn adopted_hidden(prepared: &PreparedHidden) -> JsonObject {
    let mut hidden = prepared.hidden.clone();
    hidden.insert(
        "additional_headers".to_owned(),
        Json::Object(prepared.headers.clone()),
    );
    hidden
}
pub fn apply_to_item(item: &mut StreamItem, prepared: &PreparedHidden) {
    let Some(item_hidden) = item.hidden.as_ref() else {
        return;
    };
    let mut merged = item_hidden.clone();
    for (key, value) in &prepared.hidden {
        merged.insert(key.clone(), value.clone());
    }
    let mut headers = item_headers(item_hidden);
    for (key, value) in &prepared.headers {
        headers.insert(key.clone(), value.clone());
    }
    merged.insert("additional_headers".to_owned(), Json::Object(headers));
    item.hidden = Some(merged);
}
fn item_headers(item_hidden: &JsonObject) -> AdditionalHeaders {
    match item_hidden.get("additional_headers") {
        Some(Json::Object(headers)) => headers.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            AdditionalHeaders::new()
        }
    }
}
