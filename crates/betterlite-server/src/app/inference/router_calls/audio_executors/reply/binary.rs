use std::future::ready;
use std::mem;
use std::sync::{Arc, PoisonError};

use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use futures_util::stream::{self, StreamExt as _};
use indexmap::IndexMap;
use serde_json::Number;

use super::super::handoff::Media;
use crate::api::audio_routes::calls::ServedSpeech;

// HttpxBinaryResponseContent holds the whole body, so the call reads every byte before its response metadata and its end
pub(in crate::app::inference::router_calls::audio_executors) async fn read_speech(
    served: &mut ServedSpeech,
    limit: usize,
) -> Result<Vec<u8>, GenericError> {
    let response = SpeechResponse {
        status: 200,
        content_type: served.content_type.clone(),
        headers: IndexMap::new(),
        additional_headers: JsonObject::new(),
        body: mem::replace(&mut served.body, stream::empty().boxed()),
    };
    let bytes = response.content(limit).await;
    bytes.map_err(|error| GenericError::from(plain_error(&error.to_string())))
}

// the route relays the bytes the call read, and a handed-off speech keeps them for the route to replay
pub(super) fn replayed(
    speech: ServedSpeech,
    bytes: Vec<u8>,
    media: Option<Arc<Media>>,
    answer: Json,
) -> GenericOutcome {
    let Some(slot) = media else {
        return GenericOutcome::Bytes(bytes);
    };
    let replay = ServedSpeech {
        body: stream::once(ready(Ok::<Vec<u8>, HttpError>(bytes))).boxed(),
        ..speech
    };
    *slot.speech.lock().unwrap_or_else(PoisonError::into_inner) = Some(replay);
    GenericOutcome::Json(answer)
}

// the logging summary LiteLLM writes for a binary answer, with the answer's hidden params
pub(super) fn binary_summary(content_type: Option<&str>, length: usize, answer: &Json) -> Json {
    let mut summary = JsonObject::new();
    summary.insert("object".to_owned(), Json::Text("binary".to_owned()));
    let kind = content_type.map_or(Json::Null, |text| Json::Text(text.to_owned()));
    summary.insert("content_type".to_owned(), kind);
    summary.insert("num_bytes".to_owned(), Json::Number(Number::from(length)));
    if let Json::Object(fields) = answer
        && let Some(hidden) = fields.get("_hidden_params")
    {
        summary.insert("_hidden_params".to_owned(), hidden.clone());
    }
    Json::Object(summary)
}
