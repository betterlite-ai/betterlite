use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::{Chunk, Delta};

// One item a provider stream yields: the chunk and the hidden params the item carries, when it has any.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamItem {
    pub chunk: Chunk,
    pub hidden: Option<JsonObject>,
}

// The hidden-param slot _apply_fallback_hidden_params_to_item writes, so both item types reach one merge.
impl AsMut<Option<JsonObject>> for StreamItem {
    fn as_mut(&mut self) -> &mut Option<JsonObject> {
        &mut self.hidden
    }
}

// A chunk from a fallback stream, or the one None a non-streaming fallback yields.
#[derive(Debug, Clone, PartialEq)]
pub enum Streamed {
    // boxed to satisfy the denied clippy::large_enum_variant lint
    Chunk(Box<StreamItem>),
    Empty,
}

// _stream_chunks_have_generated_content: a delta carrying output commits the stream it came from.
#[must_use]
pub fn chunks_have_generated_content(chunks: &[Chunk]) -> bool {
    chunks.iter().any(|chunk| {
        chunk
            .choices
            .first()
            .is_some_and(|choice| delta_has_generated_content(&choice.delta))
    })
}

// The delta fields B005's Delta models; audio, images, annotations and reasoning_items are deferred in docs/deviations/B311.yaml.
fn delta_has_generated_content(delta: &Delta) -> bool {
    delta
        .content
        .as_ref()
        .is_some_and(|content| !content.is_empty())
        || delta
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
        || delta.function_call.is_some()
        || delta
            .reasoning_content
            .as_ref()
            .is_some_and(|content| !content.is_empty())
        || delta
            .thinking_blocks
            .as_ref()
            .is_some_and(|blocks| !blocks.is_empty())
}

// The fallback stream's hidden params and the header map they carry, prepared once per adoption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedHidden {
    pub hidden: JsonObject,
    pub headers: AdditionalHeaders,
}

// _prepare_fallback_hidden_params: a non-dict additional_headers leaves the wrapper with an empty map.
#[must_use]
pub fn prepare(hidden: JsonObject) -> PreparedHidden {
    let headers = match hidden.get("additional_headers") {
        Some(Json::Object(headers)) => headers.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            AdditionalHeaders::new()
        }
    };
    PreparedHidden { hidden, headers }
}

// adopt_fallback_response_headers: a replacement, not a merge, so the failed attempt's metadata cannot leak; an empty fallback hidden map changes nothing.
#[must_use]
pub fn adopted(prepared: &PreparedHidden) -> Option<(JsonObject, JsonObject)> {
    if prepared.hidden.is_empty() {
        return None;
    }
    let mut hidden = prepared.hidden.clone();
    hidden.insert(
        "additional_headers".to_owned(),
        Json::Object(prepared.headers.clone()),
    );
    let mut base_hidden = hidden.clone();
    base_hidden.insert("response_cost".to_owned(), Json::Null);
    Some((hidden, base_hidden))
}

// _apply_fallback_hidden_params_to_item: the fallback's values win, and the item's own headers survive under them.
pub fn apply_to_item<T: AsMut<Option<JsonObject>>>(item: &mut T, prepared: &PreparedHidden) {
    let hidden = item.as_mut();
    let Some(item_hidden) = hidden.as_ref() else {
        return;
    };
    let item_headers = match item_hidden.get("additional_headers") {
        Some(Json::Object(headers)) => headers.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            AdditionalHeaders::new()
        }
    };
    let mut merged = item_hidden.clone();
    for (key, value) in &prepared.hidden {
        merged.insert(key.clone(), value.clone());
    }
    let mut headers = item_headers;
    for (key, value) in &prepared.headers {
        headers.insert(key.clone(), value.clone());
    }
    merged.insert("additional_headers".to_owned(), Json::Object(headers));
    *hidden = Some(merged);
}
