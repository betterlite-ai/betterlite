use super::AudioState;
use super::calls::{
    AudioCallType, AudioFailure, ServedSpeech, SpeechCallInput, generic_failure, text_field,
};
use super::headers::{
    ServedTarget, ensure_content_type, fill_user, key_view, request_call_id, success_headers,
};
use super::render;
use crate::auth::auth_identity::AuthContext;
use async_stream::stream;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::audio_routes::{SpeechRequestError, decode_speech_request};
use betterlite_core::api::request_form::file_size::UploadErrorFacts;
use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::speech::request::{SpeechFormat, SpeechOptions};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use std::io;
pub(super) async fn speech(
    State(state): State<AudioState>,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let identity = caller.as_ref().map(|Extension(context)| context);
    let sections = &state.config.sections;
    let include_call_id = sections.error_body_call_id.include_call_id_in_error_body;
    let call_id = request_call_id(&headers);
    let mut data = match decode_body(&body, &call_id, include_call_id) {
        Ok(data) => data,
        Err(response) => return response,
    };
    prepare_data(&mut data, identity, state.user_model.as_deref(), &call_id);
    let served = match provider_call(&state, &mut data, &call_id, include_call_id).await {
        Ok(served) => served,
        Err(response) => return response,
    };
    success_response(served, &state, identity, &data, &call_id).await
}
fn decode_body(body: &Bytes, call_id: &str, include_call_id: bool) -> Result<JsonObject, Response> {
    match decode_speech_request(body, &ApiLimits::default()) {
        Ok(data) => Ok(data),
        Err(SpeechRequestError::TooLarge { limit }) => Err(render::refused(
            UploadErrorFacts {
                status: 413,
                error_type: "invalid_request_error",
                param: "body",
                code: "request_too_large",
            },
            format!("the request body is larger than {limit} bytes"),
            call_id,
            include_call_id,
        )),
        Err(error @ SpeechRequestError::Json { .. }) => Err(render::speech_failure(
            AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None)),
            call_id,
            include_call_id,
        )),
    }
}
fn prepare_data(
    data: &mut JsonObject,
    caller: Option<&AuthContext>,
    user_model: Option<&str>,
    call_id: &str,
) {
    data.insert(
        String::from("litellm_call_id"),
        Json::Text(call_id.to_owned()),
    );
    fill_user(data, caller);
    if let Some(user_model) = user_model.filter(|text| !text.is_empty()) {
        data.insert(String::from("model"), Json::Text(user_model.to_owned()));
    }
}
async fn provider_call(
    state: &AudioState,
    data: &mut JsonObject,
    call_id: &str,
    include_call_id: bool,
) -> Result<ServedSpeech, Response> {
    if let Some(hooks) = state.hooks.as_ref() {
        if let Err(failure) = hooks.pre_call(AudioCallType::Speech, data, call_id).await {
            return Err(render::speech_failure(failure, call_id, include_call_id));
        }
    }
    let options = speech_options(data);
    let Some(model) = text_field(data, "model") else {
        return Err(missing_argument("model", call_id, include_call_id));
    };
    let Some(input) = text_field(data, "input") else {
        return Err(missing_argument("input", call_id, include_call_id));
    };
    let Some(voice) = text_field(data, "voice") else {
        return Err(missing_argument("voice", call_id, include_call_id));
    };
    state
        .calls
        .speech(SpeechCallInput {
            model,
            input,
            voice,
            options: &options,
        })
        .await
        .map_err(|failure| render::speech_failure(failure, call_id, include_call_id))
}
async fn success_response(
    served: ServedSpeech,
    state: &AudioState,
    caller: Option<&AuthContext>,
    data: &JsonObject,
    call_id: &str,
) -> Response {
    let sections = &state.config.sections;
    let include_call_id = sections.error_body_call_id.include_call_id_in_error_body;
    let target = ServedTarget {
        call_id,
        model_id: &served.model_id,
        api_base: &served.api_base,
    };
    let mut response_headers = success_headers(
        sections.detailed_timing,
        key_view(caller),
        &target,
        data,
        Vec::new(),
    );
    if let Some(hooks) = state.hooks.as_ref() {
        match hooks.response_headers(AudioCallType::Speech, data).await {
            Ok(callback) => response_headers.extend(callback),
            Err(failure) => return render::speech_failure(failure, call_id, include_call_id),
        }
    }
    let requested = text_field(data, "response_format");
    let media_type = media_type(served.content_type.as_deref(), requested);
    ensure_content_type(&mut response_headers, &media_type);
    (
        response_headers,
        speech_body(served.body, sections.audio_routes.audio_speech_chunk_size),
    )
        .into_response()
}
fn speech_options(data: &JsonObject) -> SpeechOptions {
    SpeechOptions {
        response_format: text_field(data, "response_format")
            .and_then(requested_media_type)
            .and_then(|(_mime, format)| format),
        speed: match data.get("speed") {
            Some(Json::Number(number)) => number.to_string().parse::<Decimal>().ok(),
            Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
            | None => None,
        },
        instructions: text_field(data, "instructions").map(str::to_owned),
        extra_headers: IndexMap::new(),
    }
}
fn missing_argument(argument: &str, call_id: &str, include_call_id: bool) -> Response {
    let failure = AudioFailure::Other(generic_failure(
        format!("the speech request has no {argument}"),
        None,
        None,
        None,
        None,
    ));
    render::speech_failure(failure, call_id, include_call_id)
}
fn media_type(upstream: Option<&str>, requested: Option<&str>) -> String {
    let upstream = upstream
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if upstream.starts_with("audio/") {
        return upstream;
    }
    requested.and_then(requested_media_type).map_or_else(
        || String::from("audio/mpeg"),
        |(mime, _format)| String::from(mime),
    )
}
fn requested_media_type(text: &str) -> Option<(&'static str, Option<SpeechFormat>)> {
    match text.to_lowercase().as_str() {
        "aac" => Some(("audio/aac", Some(SpeechFormat::Aac))),
        "flac" => Some(("audio/flac", Some(SpeechFormat::Flac))),
        "mp3" => Some(("audio/mpeg", Some(SpeechFormat::Mp3))),
        "mpa" => Some(("audio/m4a", None)),
        "mpga" => Some(("audio/mpga", None)),
        "opus" => Some(("audio/opus", Some(SpeechFormat::Opus))),
        "pcm" => Some(("audio/pcm", Some(SpeechFormat::Pcm))),
        "wav" => Some(("audio/wav", Some(SpeechFormat::Wav))),
        _ => None,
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
                        let chunk = std::mem::replace(&mut buffer, rest);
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
