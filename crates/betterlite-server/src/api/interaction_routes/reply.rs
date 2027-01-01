use std::sync::{Arc, Mutex, PoisonError};

use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_handler::async_iterator::InteractionsAsyncIterator;
use betterlite_core::api::responses_handler::error::InteractionsStreamError;
use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::streaming::AsyncStreamingConfig;
use betterlite_interactions::types::json::Object as InteractionObject;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::studio_interactions::config::GoogleInteractionsConfig;
use futures_util::{Stream, StreamExt as _, stream};
use serde::Serialize;

use super::calls::Failure;
use crate::api::responses_routes::provider::bridge::BridgedError;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::{class_stream_failure, stream_failure};
use crate::error_body::json_error;
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

pub(crate) type FailureSlot = Arc<Mutex<Option<ErrorClass>>>;

pub(crate) enum Answer {
    Json {
        body: Object,
        hidden: Object,
    },
    Stream {
        items: ItemStream,
        hidden: Object,
        class: FailureSlot,
    },
}

impl Answer {
    pub(crate) fn json<T>(value: &T, params: &InteractionObject) -> Result<Self, Failure>
    where
        T: Serialize,
    {
        let mut body: Object = serde_json::from_value(serde_json::to_value(value)?)?;
        body.remove("_hidden_params");
        let hidden = serde_json::from_value(serde_json::to_value(params)?)?;
        Ok(Self::Json { body, hidden })
    }

    pub(crate) fn native(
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
            items: frames(iterator.into_stream(), |error| {
                stream_failure(error.to_string())
            }),
            hidden,
            class: FailureSlot::default(),
        })
    }

    pub(crate) fn bridged(iterator: InteractionsAsyncIterator<BridgedError>) -> Self {
        let events = stream::unfold(iterator, |mut source| async move {
            let next = source.next_event().await?;
            Some((next, source))
        });
        let class = FailureSlot::default();
        let raised = Arc::clone(&class);
        Self::Stream {
            items: frames(events, move |error| bridged_failure(error, &raised)),
            hidden: Object::new(),
            class,
        }
    }
}

fn bridged_failure(
    error: &InteractionsStreamError<BridgedError>,
    slot: &FailureSlot,
) -> StreamFailure {
    let InteractionsStreamError::Upstream(BridgedError::Event(class)) = error else {
        return stream_failure(error.to_string());
    };
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(class.clone());
    class_stream_failure(class)
}

fn frames<Source, Chunk, Error, Classify>(source: Source, classify: Classify) -> ItemStream
where
    Source: Stream<Item = Result<Chunk, Error>> + Send + 'static,
    Chunk: Serialize,
    Error: Send + 'static,
    Classify: Fn(&Error) -> StreamFailure + Send + 'static,
{
    source
        .map(move |chunk| {
            let item = chunk.map_err(|error| classify(&error))?;
            let mut body: JsonObject =
                converted(item).map_err(|class| class_stream_failure(&class))?;
            body.shift_remove("_hidden_params");
            Ok(StreamItem::Chunk(StreamChunk {
                body,
                kind: ChunkKind::Event,
                hidden: JsonObject::new(),
            }))
        })
        .boxed()
}

pub(super) fn reserved(field: &str) -> Response {
    let message = format!("{field} is reserved for interaction server configuration");
    json_error(
        StatusCode::BAD_REQUEST,
        &message,
        "invalid_request_error",
        "400",
    )
}
