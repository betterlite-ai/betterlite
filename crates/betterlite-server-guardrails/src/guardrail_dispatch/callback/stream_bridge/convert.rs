use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::cato::error::ModelStreamError;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::presidio_streams::StreamEvent;
use serde_json::value::{RawValue, to_raw_value};

use crate::guardrails::responses_translation::block_events::guardrail_json::to_guardrail;

pub(super) trait OutputItem: Sized + Send + 'static {
    fn into_stream_item(self) -> Result<StreamItem, GuardrailFailure>;
}

pub(super) trait FeedEvent: Sized + Send + 'static {
    fn from_item(item: StreamItem) -> Result<Self, GuardrailFailure>;
}

fn json_failure(source: &serde_json::Error) -> GuardrailFailure {
    GuardrailFailure::Http {
        status: 500,
        detail: format!("the streamed event is not JSON: {source}"),
    }
}

fn raw_to_guardrail(raw: &RawValue) -> Result<GuardrailValue, GuardrailFailure> {
    match serde_json::from_str::<JsonValue>(raw.get()) {
        Ok(parsed) => Ok(to_guardrail(&parsed)),
        Err(source) => Err(json_failure(&source)),
    }
}

fn is_chat_chunk(value: &GuardrailValue) -> bool {
    let GuardrailValue::Object(fields) = value else {
        return false;
    };
    matches!(
        fields.get("object"),
        Some(GuardrailValue::Text(object)) if object == "chat.completion.chunk"
    )
}

fn into_stream_event(item: StreamItem) -> Result<StreamEvent, GuardrailFailure> {
    match item {
        StreamItem::Bytes(bytes) => Ok(StreamEvent::Bytes(bytes)),
        StreamItem::Json(value) => {
            let raw = to_raw_value(&value).map_err(|source| json_failure(&source))?;
            if is_chat_chunk(&value) {
                Ok(StreamEvent::Chat(raw))
            } else {
                Ok(StreamEvent::Other(raw))
            }
        }
    }
}

impl OutputItem for StreamItem {
    fn into_stream_item(self) -> Result<Self, GuardrailFailure> {
        Ok(self)
    }
}

impl OutputItem for StreamEvent {
    fn into_stream_item(self) -> Result<StreamItem, GuardrailFailure> {
        match self {
            Self::Bytes(bytes) => Ok(StreamItem::Bytes(bytes)),
            Self::Chat(raw) | Self::Other(raw) => Ok(StreamItem::Json(raw_to_guardrail(&raw)?)),
        }
    }
}

impl FeedEvent for StreamItem {
    fn from_item(item: Self) -> Result<Self, GuardrailFailure> {
        match item {
            StreamItem::Bytes(bytes) => Ok(StreamItem::Bytes(bytes)),
            StreamItem::Json(value) => Ok(StreamItem::Json(value)),
        }
    }
}

impl FeedEvent for Result<StreamEvent, ModelStreamError> {
    fn from_item(item: StreamItem) -> Result<Self, GuardrailFailure> {
        let event = into_stream_event(item)?;
        Ok(Ok(event))
    }
}
