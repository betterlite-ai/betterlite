use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::rag_query_call::pipeline::QueryAnswer;
use futures_util::{StreamExt as _, stream};

use super::{RagRoutes, rejection};
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::SelectDataGenerator;
use crate::first_byte_sse::StreamedResponse;
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure, StreamSource,
};
use crate::sse_error_frames::SseFailure;
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

pub(super) async fn generate(
    state: &RagRoutes,
    source: StreamSource,
    mut headers: HeaderMap,
    (key, parts): (UserAPIKeyAuth, Parts),
    data: Object,
) -> StreamedResponse {
    let selector = SelectDataGenerator {
        generator: stream_generator(&state.server, Arc::clone(&state.cleanup), None).await,
        responses_stream_errors: false,
    };
    let mut frames = selector.select(source, key, data.into_iter().collect(), Some(parts));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    let body = async_stream::stream! {
        while let Some(frame) = frames.next().await {
            match frame {
                Ok(bytes) => yield Ok(bytes),
                Err(error) => {
                    tracing::error!(%error, "RAG Query stream failed");
                    break;
                }
            }
        }
    };
    StreamedResponse {
        status: StatusCode::OK,
        headers,
        body: body.boxed(),
    }
}

pub(super) fn source(answer: QueryAnswer) -> Result<StreamSource, serde_json::Error> {
    let mut hidden = JsonObject::new();
    let items = match answer {
        QueryAnswer::RouterStream(mut router) => {
            hidden = router.hidden_params();
            async_stream::stream! {
                loop {
                    match router.next_chunk().await {
                        Ok(Some(chunk)) => yield item(chunk),
                        Ok(None) => break,
                        Err(error) => {
                            yield Err(failure(error.to_string(), class_status(&error.class)));
                            break;
                        }
                    }
                }
                router.close().await;
            }
            .boxed()
        }
        QueryAnswer::ChatStream(chat) => buffered(chat.model_response, &mut hidden),
        QueryAnswer::ResponsesStream(body) => buffered(body, &mut hidden),
        QueryAnswer::Response(body) => buffered(
            serde_json::from_value(serde_json::to_value(body)?)?,
            &mut hidden,
        ),
    };
    Ok(StreamSource {
        items,
        hidden,
        snapshot: None,
    })
}

fn buffered(body: Json, hidden: &mut JsonObject) -> ItemStream {
    let values = if let Json::List(chunks) = body {
        chunks
    } else {
        vec![body]
    };
    if let Some(Json::Object(first)) = values.first()
        && let Some(Json::Object(params)) = first.get("_hidden_params")
    {
        hidden.clone_from(params);
    }
    stream::iter(values.into_iter().map(item)).boxed()
}

fn item(value: Json) -> Result<StreamItem, StreamFailure> {
    let Json::Object(mut body) = value else {
        return Err(failure(
            "Expected an object in the query stream".to_owned(),
            None,
        ));
    };
    let hidden = if let Some(Json::Object(params)) = body.shift_remove("_hidden_params") {
        params
    } else {
        JsonObject::new()
    };
    Ok(StreamItem::Chunk(StreamChunk {
        body,
        hidden,
        kind: ChunkKind::ModelStream,
    }))
}

const fn failure(message: String, status_code: Option<u16>) -> StreamFailure {
    StreamFailure {
        message,
        error_type: FailureType::Missing,
        param: FailureParam::Missing,
        status_code,
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}

pub(super) fn error_response(error: &SseFailure) -> Response {
    let code = error
        .status_code
        .and_then(|code| StatusCode::from_u16(code).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let text = error
        .detail
        .as_deref()
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    rejection(code, text.to_owned())
}
