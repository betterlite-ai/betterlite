use super::AudioState;
use super::calls::{
    AudioCallType, AudioFailure, ServedSpeech, SpeechCallInput, generic_failure, text_field,
    validate_speech_headers,
};
use super::headers::{ServedTarget, ensure_content_type, key_view, success_headers};
use super::routing::internal;
use super::steps::{AudioCall, Failed};
use crate::api::request_intake::IntakeCaller;
use crate::mcp::oauth_routes::body_failure;
use async_stream::stream;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::audio_routes::{SpeechRequestError, decode_speech_request};
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_core::api::request_form::file_size::UploadErrorFacts;
use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::speech_chat_bridge::media_type::resolve_speech_media_type;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::speech::request::{SpeechFormat, SpeechOptions};
use betterlite_router::routing_timeouts::plan::RequestTimeouts;
use betterlite_router::routing_timeouts::seconds::Seconds;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use serde_json::Number;
use std::{io, mem, str::from_utf8};
pub(super) async fn speech(
    State(state): State<AudioState>,
    caller: IntakeCaller,
    body: Bytes,
) -> Response {
    let call = match AudioCall::start(&state, &caller, AudioCallType::Speech) {
        Ok(call) => call,
        Err(response) => return *response,
    };
    // the data LiteLLM's handler holds before it reads the body
    let mut data = JsonObject::new();
    data.insert(
        String::from("litellm_call_id"),
        Json::Text(call.call_id.clone()),
    );
    match served_speech(&call, &body, &mut data).await {
        Ok(served) => success_response(served, &call, &data).await,
        Err(failed) => call.answer_failure(&data, *failed).await,
    }
}
// the handler's try block in LiteLLM's order; data always holds what a failure hook would see at that point
async fn served_speech(
    call: &AudioCall<'_>,
    body: &Bytes,
    data: &mut JsonObject,
) -> Result<(ServedSpeech, JsonMap), Box<Failed>> {
    let mut decoded = decode_body(call, body)?;
    // the trusted call id wins over a client-supplied one, as `data = orjson.loads(body) | data` does
    decoded.insert(
        String::from("litellm_call_id"),
        Json::Text(call.call_id.clone()),
    );
    *data = decoded;
    call.prepare(data)?;
    let user_model = call.state.user_model.as_deref();
    if let Some(chosen) = user_model.filter(|text| !text.is_empty()) {
        data.insert(String::from("model"), Json::Text(chosen.to_owned()));
    }
    call.pre_call(data).await?;
    provider_call(call, data).await
}
fn decode_body(call: &AudioCall<'_>, body: &Bytes) -> Result<JsonObject, Box<Failed>> {
    match decode_speech_request(body, &ApiLimits::default()) {
        Ok(data) => Ok(data),
        Err(SpeechRequestError::TooLarge { limit }) => Err(call.refuse(
            UploadErrorFacts {
                status: 413,
                error_type: "invalid_request_error",
                param: "body",
                code: "request_too_large",
            },
            format!("the request body is larger than {limit} bytes"),
        )),
        Err(SpeechRequestError::Json { source })
            if !body.is_empty()
                && from_utf8(body).is_ok()
                && (source.is_syntax() || source.is_eof()) =>
        {
            // orjson.loads raises a JSONDecodeError, which the failure hook sees before the route answers the body error
            let failure = generic_failure(source.to_string(), None, None, None, None);
            Err(Box::new(Failed {
                failure: AudioFailure::Other(failure),
                response: body_failure(&RequestBodyError::InvalidJson),
            }))
        }
        Err(error @ SpeechRequestError::Json { .. }) => Err(call.fail(AudioFailure::Other(
            generic_failure(error.to_string(), None, None, None, None),
        ))),
    }
}
async fn provider_call(
    call: &AudioCall<'_>,
    data: &JsonObject,
) -> Result<(ServedSpeech, JsonMap), Box<Failed>> {
    let input = speech_input(data).map_err(|error| call.fail(error))?;
    let calls = &call.state.calls;
    if let Some(server) = calls.server() {
        let reply = call.route(server, data, None, input.api_key).await?;
        let served = reply
            .speech
            .ok_or_else(|| call.fail(internal("missing speech response")))?;
        return Ok((served, reply.hidden));
    }
    let served = calls
        .speech(input)
        .await
        .map_err(|error| call.fail(error))?;
    Ok((served, JsonMap::new()))
}

pub(crate) fn speech_input(data: &JsonObject) -> Result<SpeechCallInput<'_>, AudioFailure> {
    let Some(model) = text_field(data, "model") else {
        return Err(missing_argument("model"));
    };
    let Some(input) = text_field(data, "input") else {
        return Err(missing_argument("input"));
    };
    let voice = optional_field(data, "voice")?;
    let api_key = match text_field(data, "api_key") {
        Some(key) => Some(SecretString::from(key)),
        None => optional_field(data, "api_key")?,
    };
    let (options, headers_supplied) = speech_options(data)?;
    let timeouts = RequestTimeouts {
        timeout: optional_field(data, "timeout")?.map(Seconds),
        request_timeout: optional_field(data, "request_timeout")?.map(Seconds),
        stream_timeout: optional_field(data, "stream_timeout")?.map(Seconds),
        stream: optional_field(data, "stream")?.unwrap_or(false),
    };
    Ok(SpeechCallInput {
        model,
        input,
        voice,
        api_key,
        organization: optional_field(data, "organization")?,
        project: optional_field(data, "project")?,
        custom_llm_provider: optional_field(data, "custom_llm_provider")?,
        headers_supplied,
        response_format: text_field(data, "response_format").map(str::to_owned),
        options,
        timeouts,
        metadata: optional_field(data, "metadata")?,
    })
}
async fn success_response(
    (served, hidden): (ServedSpeech, JsonMap),
    call: &AudioCall<'_>,
    data: &JsonObject,
) -> Response {
    let sections = &call.state.config.sections;
    let target = ServedTarget {
        hidden,
        call_id: &call.call_id,
        model_id: &served.model_id,
        api_base: &served.api_base,
        cache_key: None,
    };
    let response_cost = served.response_cost.and_then(|cost| {
        let value = cost.normalize().to_string().parse::<Number>().ok()?;
        Some((RESPONSE_COST_HEADER.to_owned(), JsonValue::Number(value)))
    });
    let mut response_headers = success_headers(
        sections.detailed_timing,
        key_view(call.caller.auth.as_ref()),
        target,
        data,
        response_cost.into_iter().collect(),
    );
    // the speech answer is a byte stream, so the headers hook reads null as the response
    call.served(data, &JsonValue::Null, &mut response_headers)
        .await;
    let media_type = resolve_speech_media_type(
        served.content_type.as_deref(),
        text_field(data, "response_format"),
    );
    ensure_content_type(&mut response_headers, media_type.as_str());
    (
        response_headers,
        speech_body(served.body, sections.audio_routes.audio_speech_chunk_size),
    )
        .into_response()
}
fn speech_options(data: &JsonObject) -> Result<(SpeechOptions, bool), AudioFailure> {
    match data.get("ref_audio") {
        None | Some(Json::Null) => {}
        Some(Json::Text(_) | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(unsupported_ref_audio());
        }
    }
    let supplied = optional_field(data, "extra_headers")?;
    let headers_supplied = supplied.is_some();
    let extra_headers = supplied.unwrap_or_default();
    validate_speech_headers(&extra_headers)?;
    let options = SpeechOptions {
        response_format: text_field(data, "response_format").and_then(speech_format),
        speed: match data.get("speed") {
            Some(Json::Number(number)) => number.to_string().parse::<Decimal>().ok(),
            Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
            | None => None,
        },
        instructions: text_field(data, "instructions").map(str::to_owned),
        extra_headers,
    };
    Ok((options, headers_supplied))
}
pub(super) fn optional_field<T>(data: &JsonObject, name: &str) -> Result<Option<T>, AudioFailure>
where
    T: DeserializeOwned,
{
    serde_json::to_vec(&data.get(name))
        .and_then(|encoded| serde_json::from_slice(&encoded))
        .map_err(|_invalid| {
            AudioFailure::Other(generic_failure(
                format!("the speech request has an invalid {name}"),
                Some(String::from("invalid_request_error")),
                Some(name.to_owned()),
                Some(400),
                None,
            ))
        })
}

fn unsupported_ref_audio() -> AudioFailure {
    AudioFailure::Other(generic_failure(
        String::from("the speech endpoint does not support the parameter ref_audio"),
        Some(String::from("invalid_request_error")),
        Some(String::from("ref_audio")),
        Some(400),
        None,
    ))
}
fn missing_argument(argument: &str) -> AudioFailure {
    AudioFailure::Other(generic_failure(
        format!("the speech request has no {argument}"),
        None,
        None,
        None,
        None,
    ))
}
fn speech_format(text: &str) -> Option<SpeechFormat> {
    let lowered = text.to_lowercase();
    match lowered.as_str() {
        "aac" => Some(SpeechFormat::Aac),
        "flac" => Some(SpeechFormat::Flac),
        "mp3" => Some(SpeechFormat::Mp3),
        "opus" => Some(SpeechFormat::Opus),
        "pcm" => Some(SpeechFormat::Pcm),
        "wav" => Some(SpeechFormat::Wav),
        _other => None,
    }
}
fn speech_body(
    mut source: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    chunk_size: usize,
) -> Body {
    Body::from_stream(stream! {
        let mut buffer: Vec<u8> = Vec::new();
        while let Some(item) = source.next().await {
            match item {
                Ok(bytes) => {
                    buffer.extend_from_slice(&bytes);
                    while buffer.len() >= chunk_size {
                        let rest = buffer.split_off(chunk_size);
                        let chunk = mem::replace(&mut buffer, rest);
                        yield Ok(Bytes::from(chunk));
                    }
                }
                Err(error) => {
                    yield Err(io::Error::other(error.to_string()));
                    return;
                }
            }
        }
        if !buffer.is_empty() {
            yield Ok(Bytes::from(buffer));
        }
    })
}
