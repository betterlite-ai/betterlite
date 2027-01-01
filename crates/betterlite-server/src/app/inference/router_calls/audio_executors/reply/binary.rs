use std::future::ready;
use std::sync::{Arc, PoisonError};

use betterlite_http::error::HttpError;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use futures_util::stream::{self, BoxStream, StreamExt as _};
use indexmap::IndexMap;
use serde_json::Number;

use super::super::handoff::Media;
use crate::api::audio_routes::calls::ServedSpeech;
use crate::app::inference::attempt_logging::own_call::OwnCall;

// HttpxBinaryResponseContent holds the whole body, so the logged summary counts every byte before the route relays it
pub(super) async fn speech_outcome(
    speech: ServedSpeech,
    media: Option<Arc<Media>>,
    answer: Json,
    limit: usize,
    own: Option<(OwnCall, LoggingHandle)>,
    clock: &dyn WrapperClock,
) -> Result<GenericOutcome, GenericError> {
    let ServedSpeech {
        response_cost,
        content_type,
        body,
        model_id,
        api_base,
    } = speech;
    let read = content(content_type.clone(), body, limit).await;
    // the call ends once the whole body is read, or once reading it failed
    let end = clock.now();
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(error) => {
            if let Some((call, handle)) = own {
                Box::pin(call.failed(handle, &error.class(), None, end)).await;
            }
            return Err(error);
        }
    };
    if let Some((call, handle)) = own {
        let summary = binary_summary(content_type.as_deref(), bytes.len(), &answer);
        call.logging
            .served(&handle, SuccessResult::Typed(summary), end);
    }
    let Some(slot) = media else {
        return Ok(GenericOutcome::Bytes(bytes));
    };
    let replay = ServedSpeech {
        response_cost,
        content_type,
        body: stream::once(ready(Ok::<Vec<u8>, HttpError>(bytes))).boxed(),
        model_id,
        api_base,
    };
    *slot.speech.lock().unwrap_or_else(PoisonError::into_inner) = Some(replay);
    Ok(GenericOutcome::Json(answer))
}

async fn content(
    content_type: Option<String>,
    body: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    limit: usize,
) -> Result<Vec<u8>, GenericError> {
    let response = SpeechResponse {
        status: 200,
        content_type,
        headers: IndexMap::new(),
        additional_headers: JsonObject::new(),
        body,
    };
    let bytes = response.content(limit).await;
    bytes.map_err(|error| GenericError::from(plain_error(&error.to_string())))
}

// the logging summary LiteLLM writes for a binary answer, with the answer's hidden params
fn binary_summary(content_type: Option<&str>, length: usize, answer: &Json) -> Json {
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
