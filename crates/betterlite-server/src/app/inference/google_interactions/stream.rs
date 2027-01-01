use std::fmt::Display;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_handler::async_iterator::InteractionsAsyncIterator;
use betterlite_core::api::responses_handler::error::InteractionsStreamError;
use betterlite_error::envelope::WireField;
use betterlite_error::error::class_message;
use betterlite_http::interactions::streaming::AsyncStreamingConfig;
use betterlite_interactions::types::json::Object as InteractionObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::studio_interactions::config::GoogleInteractionsConfig;
use bytes::Bytes;
use futures_util::{Stream, StreamExt as _, stream};
use serde::Serialize;

use super::calls::Failure;
use crate::api::responses_routes::provider::bridge::BridgedError;
use crate::app::inference::router_routing::failure::stream_failure;
use crate::sse_data_generator::types::{FailureParam, FailureType, ItemStream, StreamFailure};
use crate::stream_chunks::StreamItem;

// what one interaction call answered: its JSON body, or the event frames the client reads, each with the hidden params the headers come from
pub(crate) enum Answer {
    Json { body: Object, hidden: Object },
    Stream { items: ItemStream, hidden: Object },
}

impl Answer {
    pub(super) fn json<T>(value: &T, params: &InteractionObject) -> Result<Self, Failure>
    where
        T: Serialize,
    {
        let mut body: Object = serde_json::from_value(serde_json::to_value(value)?)?;
        body.remove("_hidden_params");
        let hidden = serde_json::from_value(serde_json::to_value(params)?)?;
        Ok(Self::Json { body, hidden })
    }

    pub(super) fn native(
        iterator: <GoogleInteractionsConfig as AsyncStreamingConfig>::AsyncStream,
    ) -> Result<Self, Failure> {
        let params = &iterator.base.hidden_params;
        let mut hidden = Object::new();
        hidden.insert(
            "api_base".to_owned(),
            serde_json::to_value(&params.api_base)?,
        );
        if let Some(id) = &params.model_id {
            hidden.insert("model_id".to_owned(), JsonValue::from(id.as_str()));
        }
        hidden.insert(
            "additional_headers".to_owned(),
            serde_json::to_value(&params.additional_headers)?,
        );
        Ok(Self::Stream {
            items: frames(iterator.into_stream(), None),
            hidden,
        })
    }

    pub(super) fn bridged(iterator: InteractionsAsyncIterator<BridgedError>) -> Self {
        let events = stream::unfold(iterator, |mut source| async move {
            let next = source.next_event().await?;
            Some((next, source))
        });
        Self::Stream {
            items: frames(events, Some(bridged_failure)),
            hidden: Object::new(),
        }
    }
}

// a provider's error event ends the stream with the status, type and param of the class it maps to; any other failure ends it with its text
fn bridged_failure(error: &InteractionsStreamError<BridgedError>) -> StreamFailure {
    let InteractionsStreamError::Upstream(BridgedError::Event(class)) = error else {
        return stream_failure(error.to_string());
    };
    let details = class.metadata();
    StreamFailure {
        status_code: Some(details.status_code),
        error_type: match details.error_type {
            WireField::Missing(_) => FailureType::Missing,
            WireField::Null => FailureType::Null,
            WireField::Text(text) => FailureType::Text(text),
        },
        param: match details.param {
            WireField::Missing(_) => FailureParam::Missing,
            WireField::Null => FailureParam::Null,
            WireField::Text(text) => FailureParam::Text(text),
        },
        ..stream_failure(class_message(class))
    }
}

// each chunk as one SSE data frame without its hidden params or null fields; the stream generator adds the [DONE] frame
fn frames<Source, Chunk, Error>(
    source: Source,
    classify: Option<fn(&Error) -> StreamFailure>,
) -> ItemStream
where
    Source: Stream<Item = Result<Chunk, Error>> + Send + 'static,
    Chunk: Serialize,
    Error: Display,
{
    source
        .map(|chunk| {
            let item = chunk.map_err(|error| {
                classify.map_or_else(
                    || stream_failure(error.to_string()),
                    |raised| raised(&error),
                )
            })?;
            let mut fields: Object = serde_json::to_value(item)
                .and_then(serde_json::from_value)
                .map_err(|error| stream_failure(error.to_string()))?;
            fields.retain(|name, value| name != "_hidden_params" && !value.is_null());
            let text = serde_json::to_string(&fields)
                .map_err(|error| stream_failure(error.to_string()))?;
            Ok(StreamItem::Bytes(Bytes::from(format!("data: {text}\n\n"))))
        })
        .boxed()
}
