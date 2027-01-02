pub(super) mod binary;
mod tests;

use std::sync::Arc;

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
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::decoder::{AudioDecodeLimits, decode_audio_duration};
use betterlite_openai::chat::deployment::Provider;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_sdk::call_wrapper::metadata::{
    MetadataUpdate, ResponseMetadataUpdater as _, update_answer,
};
use betterlite_sdk::call_wrapper::ports::CallTimes;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use serde_json::Number;

use self::binary::{binary_summary, read_speech, replayed};
use super::AudioExecutor;
use super::handoff::Media;
use crate::api::audio_routes::calls::{
    AudioFailure, ServedSpeech, ServedTranscription, generic_failure, text_field,
};
use crate::app::inference::attempt_logging::own_call::OwnCall;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::own_call_logging::OwnCallLogging;

pub(super) enum Answer {
    Speech(
        Box<ServedSpeech>,
        Option<ResponseHeaders>,
        Option<Arc<Media>>,
        Option<Json>,
    ),
    Transcript(Box<ServedTranscription>, Arc<Media>),
}

impl Answer {
    pub(super) async fn finish(
        mut self,
        executor: &AudioExecutor,
        request: &GenericRequest,
        start: DateTime<FixedOffset>,
        own: Option<(OwnCall, LoggingState)>,
    ) -> Result<GenericOutcome, GenericError> {
        let bytes = match &mut self {
            Self::Speech(speech, ..) => read_speech(speech, executor.limit).await,
            Self::Transcript(..) => Ok(Vec::new()),
        };
        let end = executor.clock.now();
        let bytes_read = match bytes {
            Ok(body) => body,
            Err(error) => {
                if let Some((call, state)) = own {
                    Box::pin(call.failed_call(state, &error, end)).await;
                }
                return Err(error);
            }
        };
        let logged = own.map(|(call, state)| (call, OwnCallLogging::handle(state)));
        let handle = logged.as_ref().map(|(_, held)| held);
        let times = CallTimes { start, end };
        let result = self.stamped(executor, request, times, handle).await?;
        if let Some((call, held)) = logged {
            let summary = match &self {
                Self::Speech(speech, ..) => {
                    binary_summary(speech.content_type.as_deref(), bytes_read.len(), &result)
                }
                Self::Transcript(..) => result.clone(),
            };
            call.logging
                .served(&held, SuccessResult::Typed(summary), end);
        }
        let Self::Speech(speech, _, media, _) = self else {
            return Ok(GenericOutcome::Json(result));
        };
        Ok(replayed(*speech, bytes_read, media, result))
    }

    async fn stamped(
        &mut self,
        executor: &AudioExecutor,
        request: &GenericRequest,
        times: CallTimes,
        logged: Option<&LoggingHandle>,
    ) -> Result<Json, GenericError> {
        let update = MetadataUpdate {
            logging: request.logging.as_ref().or(logged),
            call_type: &request.call_type,
            model: text_field(&request.args, "model"),
            request: &request.args,
            times,
            answer: None,
        };
        let (mut body, mut hidden) = self.fields()?;
        if let Self::Speech(.., completion) = self
            && let Some(chat) = completion.take()
        {
            let priced = MetadataUpdate {
                logging: None,
                call_type: "acompletion",
                answer: Some(&chat),
                ..update
            };
            let mut stamped = JsonObject::new();
            executor.metadata.update(Some(&mut stamped), priced).await;
            hidden.extend(stamped.shift_remove_entry("response_cost"));
        }
        let elapsed = times.end.signed_duration_since(times.start);
        let millis = Number::from(elapsed.num_milliseconds());
        hidden.insert("_response_ms".to_owned(), Json::Number(millis));
        body.insert("_hidden_params".to_owned(), Json::Object(hidden));
        let mut result = Json::Object(body);
        update_answer(&executor.metadata, &mut result, update).await;
        Ok(result)
    }

    fn fields(&self) -> Result<(JsonObject, JsonObject), GenericError> {
        let mut hidden = JsonObject::new();
        let (body, id, base, extra) = match self {
            Self::Speech(served, headers, ..) => {
                if let Some(cost) = served.response_cost {
                    hidden.insert("response_cost".to_owned(), decimal_json(cost));
                }
                let extra = headers
                    .as_ref()
                    .map(|values| process_response_headers(HeaderSource::Upstream(&values.0)))
                    .unwrap_or_default();
                (JsonObject::new(), &served.model_id, &served.api_base, extra)
            }
            Self::Transcript(served, media) => {
                let transcript = transcript_fields(served, media, &mut hidden)?;
                let extra = served.additional_headers.clone();
                (transcript, &served.model_id, &served.api_base, extra)
            }
        };
        hidden.insert("model_id".to_owned(), Json::Text(id.clone()));
        hidden.insert("api_base".to_owned(), Json::Text(base.clone()));
        hidden.insert("additional_headers".to_owned(), Json::Object(extra));
        Ok((body, hidden))
    }
}

const DURATION: &str = "audio_transcription_duration";

fn transcript_fields(
    served: &ServedTranscription,
    media: &Media,
    hidden: &mut JsonObject,
) -> Result<JsonObject, GenericError> {
    let mut body: JsonObject = converted(&served.response)?;
    let existing = body.shift_remove("_hidden_params");
    if !matches!(body.get("duration"), Some(Json::Number(_)))
        && let Some(file) = &media.upload
        && let Some(seconds) =
            decode_audio_duration(&file.file_content, &AudioDecodeLimits::default())
    {
        hidden.insert(DURATION.to_owned(), decimal_json(seconds));
    } else if let Some(Json::Object(mut fields)) = existing
        && let Some(value @ Json::Number(_)) = fields.shift_remove(DURATION)
    {
        hidden.insert(DURATION.to_owned(), value);
    } else {
        // An unknown duration must stay absent for pricing.
    }
    if let Some(key) = &served.cache_key {
        hidden.insert("cache_key".to_owned(), Json::Text(key.clone()));
        hidden.insert("cache_hit".to_owned(), Json::Bool(true));
        hidden.insert("response_cost".to_owned(), decimal_json(Decimal::ZERO));
    } else if let Some(cost @ Json::Number(_)) = served.additional_headers.get(RESPONSE_COST_HEADER)
    {
        hidden.insert("response_cost".to_owned(), cost.clone());
    } else {
        // Only a cache hit implies zero cost when the provider omits it.
    }
    Ok(body)
}

pub(super) fn failure(
    error: AudioFailure,
    headers: Option<&ResponseHeaders>,
    provider: Option<&Provider>,
) -> GenericError {
    let (exception, received) = with_headers(error, headers);
    let class = if let (Some(Provider::OpenAi { model }), Some(_)) = (provider, headers) {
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

fn with_headers(
    error: AudioFailure,
    headers: Option<&ResponseHeaders>,
) -> (Box<ProxyException>, Option<ResponseHeaders>) {
    match error {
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
    }
}

fn classify(exception: ProxyException, headers: Option<&ResponseHeaders>) -> ErrorClass {
    let status = exception.code.parse().unwrap_or(500);
    let mut facts = extract_facts(exception.message.as_bytes(), Some(status));
    facts.response = ResponseFacts::base_llm_exception(Some(status));
    facts.status_code_is_synthesized =
        status == 500 && headers.is_none() && matches!(exception.error_type.as_str(), "" | "None");
    let mapped = status_error_class(&facts, &exception.message, "audio", None, None);
    let kind = Some(exception.error_type).filter(|name| !matches!(name.as_str(), "" | "None"));
    let param = exception.param.filter(|name| name != "None");
    let Some(mut class) = mapped.filter(|error| !matches!(error, ErrorClass::Api(_))) else {
        return ErrorClass::Api(Box::new(ApiDetails {
            status,
            context: ErrorContext {
                message: exception.message,
                model: None,
                provider: None,
                max_retries: None,
                num_retries: None,
                body_type: kind,
                body_param: param,
                body_code: exception.openai_code,
            },
        }));
    };
    set_class_message(&mut class, exception.message);
    if let ErrorClass::BadRequest(details) = &mut class {
        details.body_type = kind;
        details.body_param = param;
        details.body_code = exception.openai_code;
        return class;
    }
    if let ErrorClass::InternalServer(context) = &mut class {
        context.body_param = param;
        return class;
    }
    if let ErrorClass::RateLimit(limit) = &mut class {
        limit.context.body_param = param;
    }
    class
}
