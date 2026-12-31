use std::sync::{Arc, PoisonError};

use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::CallTimes;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use indexmap::IndexMap;
use serde_json::Number;

use super::{AudioExecutor, Media};
use crate::api::audio_routes::calls::{
    AudioFailure, ServedSpeech, ServedTranscription, generic_failure, text_field,
};
use crate::app::inference::google_sdk_call::converted;

pub(super) enum Answer {
    Speech(ServedSpeech, Option<ResponseHeaders>),
    Transcript(Box<ServedTranscription>),
}

impl Answer {
    pub(super) async fn finish(
        self,
        executor: &AudioExecutor,
        request: &GenericRequest,
        times: CallTimes,
        media: Option<Arc<Media>>,
    ) -> Result<GenericOutcome, GenericError> {
        let (mut body, mut hidden) = self.fields()?;
        let elapsed = times
            .end
            .signed_duration_since(times.start)
            .num_milliseconds();
        hidden.insert(
            "_response_ms".to_owned(),
            Json::Number(Number::from(elapsed)),
        );
        body.insert("_hidden_params".to_owned(), Json::Object(hidden));
        let mut result = Json::Object(body);
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: &request.call_type,
            model: text_field(&request.args, "model"),
            request: &request.args,
            times,
            answer: None,
        };
        update_answer(&executor.metadata, &mut result, update).await;
        if let Self::Speech(speech, _) = self {
            // RouterSingleCalls::carry_json accepts only an object for aspeech. Keep the stream live until the HTTP response owns it.
            let Some(slot) = media else {
                let limit = executor
                    .picker
                    .client
                    .calls
                    .executor
                    .client
                    .limits
                    .body_bytes;
                return binary(speech, limit).await;
            };
            *slot.speech.lock().unwrap_or_else(PoisonError::into_inner) = Some(speech);
        }
        Ok(GenericOutcome::Json(result))
    }

    fn fields(&self) -> Result<(JsonObject, JsonObject), GenericError> {
        let mut hidden = JsonObject::new();
        let (body, id, base, extra) = match self {
            Self::Speech(served, headers) => {
                if let Some(cost) = served.response_cost {
                    hidden.insert("response_cost".to_owned(), decimal_json(cost));
                }
                let extra = headers
                    .as_ref()
                    .map(|values| process_response_headers(HeaderSource::Upstream(&values.0)));
                (
                    JsonObject::new(),
                    &served.model_id,
                    &served.api_base,
                    extra.unwrap_or_default(),
                )
            }
            Self::Transcript(served) => {
                let transcript = transcript_fields(served, &mut hidden)?;
                (
                    transcript,
                    &served.model_id,
                    &served.api_base,
                    served.additional_headers.clone(),
                )
            }
        };
        hidden.insert("model_id".to_owned(), Json::Text(id.clone()));
        hidden.insert("api_base".to_owned(), Json::Text(base.clone()));
        hidden.insert("additional_headers".to_owned(), Json::Object(extra));
        Ok((body, hidden))
    }
}

fn transcript_fields(
    served: &ServedTranscription,
    hidden: &mut JsonObject,
) -> Result<JsonObject, GenericError> {
    let mut body: JsonObject = converted(&served.response)?;
    // Only the provider's measured duration is billing data. Never adopt an upstream
    // cost, model id or raw headers from a transcript's arbitrary extra fields.
    let duration = "audio_transcription_duration";
    let measured = body.shift_remove("_hidden_params");
    let seconds = if let Some(Json::Object(previous)) = &measured {
        previous.get(duration)
    } else if matches!(body.get("duration"), None | Some(Json::Null))
        && let Some(Json::Object(usage)) = body.get("usage")
        && matches!(usage.get("type"), Some(Json::Text(kind)) if kind == "duration")
    {
        usage.get("seconds")
    } else {
        None
    };
    if let Some(value @ Json::Number(_)) = seconds {
        hidden.insert(duration.to_owned(), value.clone());
    }
    if let Some(key) = &served.cache_key {
        hidden.insert("cache_key".to_owned(), Json::Text(key.clone()));
        hidden.insert(
            "response_cost".to_owned(),
            Json::Number(Number::from(0_u32)),
        );
    } else if let Some(cost @ Json::Number(_)) = served.additional_headers.get(RESPONSE_COST_HEADER)
    {
        hidden.insert("response_cost".to_owned(), cost.clone());
    }
    Ok(body)
}

// Generic SDK callers without an HTTP stream consumer receive a bounded binary answer.
async fn binary(served: ServedSpeech, limit: usize) -> Result<GenericOutcome, GenericError> {
    let response = SpeechResponse {
        status: 200,
        content_type: served.content_type,
        headers: IndexMap::new(),
        additional_headers: JsonObject::new(),
        body: served.body,
    };
    let bytes = response
        .content(limit)
        .await
        .map_err(|error| plain_error(&error.to_string()))?;
    Ok(GenericOutcome::Bytes(bytes))
}

pub(super) fn failure(error: AudioFailure, headers: Option<&ResponseHeaders>) -> GenericError {
    let (exception, received) = match error {
        AudioFailure::Other(held) | AudioFailure::Proxy(held) => {
            let raw = headers.cloned().or_else(|| {
                (!held.headers.is_empty()).then(|| held.headers.clone().into_iter().collect())
            });
            (held, raw)
        }
        AudioFailure::Http(http) => (
            generic_failure(http.detail, None, None, Some(http.status), None),
            Some(ResponseHeaders::from(&http.headers)),
        ),
    };
    let class = ErrorClass::Api(Box::new(ApiDetails {
        status: exception.code.parse().unwrap_or(500),
        context: ErrorContext {
            message: exception.message,
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: Some(exception.error_type),
            body_param: exception.param,
            body_code: exception.openai_code,
        },
    }));
    let mapped = GenericError::from(class);
    if let Some(raw) = received {
        mapped.with_response_headers(raw)
    } else {
        mapped
    }
}
