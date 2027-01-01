use std::io;
use std::sync::Arc;
use std::time::SystemTime;

use axum::body::Bytes;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::stream::BoxStream;

use super::{Answering, logged_headers};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::Raised;
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, disconnect_cleanup};
use crate::app::inference::chat_stream::{CLIENT_MODEL_KEY, logged_request};
use crate::app::inference::json_tail::{PipelineError, hooked_headers};
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::routes::completions::streaming::chunks::first_answer;
use crate::sse_data_generator::types::{ItemStream, StreamSource};
use crate::stream_cleanup::ports::RequestLogging;

// the stream's headers before its first byte, then the first chunk decides the answer as create_response does
pub(super) async fn stream_answer(
    answering: &Answering<'_>,
    data: &JsonMap,
    items: ItemStream,
    hidden: JsonMap,
) -> Result<Response, LlmApiFailure> {
    let tail = &answering.tail;
    let cost = hidden.get("response_cost").cloned();
    let custom = logged_headers(answering, data, &hidden, cost)?;
    let headers = hooked_headers(tail, data, &JsonValue::Null, custom).await;
    let source = StreamSource {
        items,
        hidden: serde_json::from_value::<JsonObject>(JsonValue::Object(hidden))
            .map_err(PipelineError::from)?,
        snapshot: None,
    };
    let frames = Box::pin(generated(answering, data, source)).await?;
    Ok(first_answer(frames, &headers, answering.include).await)
}

// select_data_generator's stream, with B8605's cleanup over the request's logging state
async fn generated(
    answering: &Answering<'_>,
    data: &JsonMap,
    source: StreamSource,
) -> Result<BoxStream<'static, Result<Bytes, io::Error>>, LlmApiFailure> {
    let server = answering.server;
    let logged = logged_request(server, Some(answering.logging), None).map_err(|error| {
        LlmApiFailure::from(Raised {
            status: None,
            message: error.to_string(),
        })
    })?;
    let logging: Arc<dyn RequestLogging> = Arc::new(ChatRequestLogging {
        logged,
        tracker: server.shared.http.tracker.clone(),
        now: SystemTime::now,
    });
    let cleanup = disconnect_cleanup(server, logging, answering.call_id);
    let generator = stream_generator(server, Arc::new(cleanup), None).await;
    let mut request_data = data.clone();
    // _process_llm_request hands the stream generators the model the client asked for
    if let Some(model) = answering.client_model {
        request_data.insert(CLIENT_MODEL_KEY.to_owned(), JsonValue::from(model));
    }
    Ok(generator.generate(GeneratorInput {
        response: source,
        key: answering.tail.key.clone(),
        request_data: request_data.into_iter().collect(),
        request: Some(answering.tail.request.clone()),
        responses_stream_errors: false,
    }))
}
