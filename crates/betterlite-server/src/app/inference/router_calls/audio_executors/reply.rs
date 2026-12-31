use std::sync::{Arc, PoisonError};

use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::message::set_class_message;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::facts::ResponseFacts;
use betterlite_error::openai::body::OpenaiErrorBody;
use betterlite_error::openai::{OpenaiExceptionInput, map_openai_exception};
use betterlite_error::parse::extract_facts;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_error::status::status_error_class;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::decoder::{AudioDecodeLimits, decode_audio_duration};
use betterlite_openai::chat::deployment::Provider;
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

use super::AudioExecutor;
use super::handoff::Media;
use crate::api::audio_routes::calls::{
    AudioFailure, ServedSpeech, ServedTranscription, generic_failure, text_field,
};
use crate::app::inference::google_sdk_call::converted;

pub(super) enum Answer {
    Speech(ServedSpeech, Option<ResponseHeaders>, Option<Arc<Media>>),
    Transcript(Box<ServedTranscription>, Arc<Media>),
}

impl Answer {
    pub(super) async fn finish(
        self,
        executor: &AudioExecutor,
        request: &GenericRequest,
        times: CallTimes,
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
        if let Self::Speech(speech, _, media) = self {
            // RouterSingleCalls::carry_json accepts only an object for aspeech. Keep the stream live until the HTTP response owns it.
            let Some(slot) = media else {
                return binary(speech, executor.limit).await;
            };
            *slot.speech.lock().unwrap_or_else(PoisonError::into_inner) = Some(speech);
        }
        Ok(GenericOutcome::Json(result))
    }

    fn fields(&self) -> Result<(JsonObject, JsonObject), GenericError> {
        let mut hidden = JsonObject::new();
        let (body, id, base, extra) = match self {
            Self::Speech(served, headers, _) => {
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
            Self::Transcript(served, media) => {
                let transcript = transcript_fields(served, media, &mut hidden)?;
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

const DURATION: &str = "audio_transcription_duration";

fn duration(body: &JsonObject, measured: Option<&Json>, media: &Media) -> Option<Json> {
    if matches!(body.get("duration"), Some(Json::Number(_))) {
        return None;
    }
    let usage = body.get("usage");
    if let Some(Json::Object(fields)) = usage
        && text_field(fields, "type") == Some("tokens")
    {
        return None;
    }
    let bytes = &media.upload.as_ref()?.file_content;
    if let Some(seconds) = decode_audio_duration(bytes, &AudioDecodeLimits::default()) {
        return Some(decimal_json(seconds));
    }
    // Never adopt a provider-supplied cost, deployment id or headers from transcript extras.
    for (source, name) in [(measured, DURATION), (usage, "seconds")] {
        if let Some(Json::Object(fields)) = source
            && let Some(value @ Json::Number(_)) = fields.get(name)
        {
            return Some(value.clone());
        }
    }
    None
}

fn transcript_fields(
    served: &ServedTranscription,
    media: &Media,
    hidden: &mut JsonObject,
) -> Result<JsonObject, GenericError> {
    let mut body: JsonObject = converted(&served.response)?;
    let measured = body.shift_remove("_hidden_params");
    if let Some(value) = duration(&body, measured.as_ref(), media) {
        hidden.insert(DURATION.to_owned(), value);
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

pub(super) fn failure(
    error: AudioFailure,
    headers: Option<&ResponseHeaders>,
    provider: &Provider,
) -> GenericError {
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
    let class = if let Provider::OpenAi { model } = provider
        && headers.is_some()
    {
        map_openai_exception(&OpenaiExceptionInput {
            model: model.clone(),
            custom_llm_provider: "openai".to_owned(),
            error_str: exception.message,
            status_code: exception.code.parse().ok(),
            status_code_is_synthesized: false,
            message: None,
            body: Some(OpenaiErrorBody {
                kind: Some(exception.error_type).filter(|kind| !kind.is_empty()),
                param: exception.param,
                code: exception.openai_code,
                message: None,
                error: None,
            }),
        })
    } else {
        classify(*exception, received.as_ref())
    };
    let mapped = GenericError::from(class);
    if let Some(raw) = received {
        mapped.with_response_headers(raw)
    } else {
        mapped
    }
}

fn classify(exception: ProxyException, headers: Option<&ResponseHeaders>) -> ErrorClass {
    let status = exception.code.parse().unwrap_or(500);
    let mut facts = extract_facts(exception.message.as_bytes(), Some(status));
    facts.response = ResponseFacts::base_llm_exception(Some(status));
    // Embedded provider errors may carry a synthesized 500 with a null type.
    facts.status_code_is_synthesized =
        status == 500 && headers.is_none() && matches!(exception.error_type.as_str(), "" | "None");
    let mapped = status_error_class(&facts, &exception.message, "audio", None, None);
    let Some(mut class) = mapped.filter(|kind| !matches!(kind, ErrorClass::Api(_))) else {
        return ErrorClass::Api(Box::new(ApiDetails {
            status,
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
    };
    set_class_message(&mut class, exception.message);
    if let ErrorClass::BadRequest(details) = &mut class {
        details.body_type = Some(exception.error_type);
        details.body_param = exception.param;
        details.body_code = exception.openai_code;
        return class;
    }
    if let ErrorClass::InternalServer(context) = &mut class {
        context.body_param = exception.param;
        return class;
    }
    if let ErrorClass::RateLimit(limit) = &mut class {
        limit.context.body_param = exception.param;
    }
    class
}
