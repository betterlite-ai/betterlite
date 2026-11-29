use crate::chat_stream_fallback::adoption::PreparedHidden;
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
