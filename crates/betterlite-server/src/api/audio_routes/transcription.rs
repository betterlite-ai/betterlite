use super::AudioState;
use super::calls::{
    AudioCallType, AudioFailure, ServedTranscription, TranscriptionCallInput, generic_failure,
    text_field,
};
use super::headers::{ServedTarget, key_view, success_headers};
use super::routing::Routed;
use super::steps::{AudioCall, Failed};
use super::transcription_form::{
    FILE_FIELD, check_upload_size, file_upload, form_data, parse_form, resolve_model,
    validation_response,
};
use super::upload::{NamedUpload, NoFiles};
use crate::api::request_intake::IntakeCaller;
use axum::Json as AxumJson;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_form::values::{UploadFile, get_form_data};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::{AudioFile, ProcessedAudioFile, process_audio_file};
use betterlite_openai::openai_base_config::Object as JsonMap;
use std::sync::Arc;
pub(super) async fn transcription(
    State(state): State<AudioState>,
    caller: IntakeCaller,
    body: Bytes,
) -> Response {
    let call = match AudioCall::start(&state, &caller, AudioCallType::Transcription) {
        Ok(call) => call,
        Err(response) => return *response,
    };
    // FastAPI parses the form for File(...) before the handler runs, so its refusals never reach the failure hook
    let parts = match parse_form(&caller.headers, &body, &call.call_id, call.include_call_id) {
        Ok(parts) => parts,
        Err(response) => return *response,
    };
    // the data LiteLLM's handler holds before get_form_data reads the fields
    let mut data = JsonObject::new();
    data.insert(
        String::from("litellm_call_id"),
        Json::Text(call.call_id.clone()),
    );
    let fields = match get_form_data(&parts) {
        Ok(fields) => fields,
        Err(error) => {
            let failure = generic_failure(error.to_string(), None, None, None, None);
            let failed = call.fail(AudioFailure::Other(failure));
            return call.answer_failure(&data, *failed).await;
        }
    };
    let Some(upload) = file_upload(&fields) else {
        return validation_response();
    };
    data = form_data(&fields, &call.call_id);
    match served_transcription(&call, upload, &mut data).await {
        Ok(served) => successful_response(served, &call, &data).await,
        Err(failed) => call.answer_failure(&data, *failed).await,
    }
}
// the handler's try block in LiteLLM's order; data always holds what a failure hook would see at that point
async fn served_transcription(
    call: &AudioCall<'_>,
    upload: &UploadFile,
    data: &mut JsonObject,
) -> Result<(ServedTranscription, JsonMap), Box<Failed>> {
    call.prepare(data)?;
    let state = call.state;
    resolve_model(data, &state.config, state.user_model.as_deref());
    filename_check(Some(upload.filename.as_str())).map_err(|failure| call.fail(failure))?;
    check_upload_size(data, upload, &state.config)
        .map_err(|refusal| call.refuse(refusal.facts(), refusal.to_string()))?;
    let (mut named, processed) = open_upload(call, upload)?;
    let outcome = hooked_call(call, data, processed).await;
    named.close();
    outcome
}
fn open_upload(
    call: &AudioCall<'_>,
    upload: &UploadFile,
) -> Result<(NamedUpload, ProcessedAudioFile), Box<Failed>> {
    let mut named = NamedUpload::new(
        upload.filename.clone(),
        upload.content.clone(),
        Arc::clone(&call.state.upload_closes),
    );
    match process_audio_file(AudioFile::Stream(&mut named), &NoFiles) {
        Ok(processed) => Ok((named, processed)),
        Err(error) => {
            named.close();
            let failure = generic_failure(error.to_string(), None, None, None, None);
            Err(call.fail(AudioFailure::Other(failure)))
        }
    }
}
// pre_call_hook with call type transcription, then the provider call, while the upload stays open
async fn hooked_call(
    call: &AudioCall<'_>,
    data: &mut JsonObject,
    processed: ProcessedAudioFile,
) -> Result<(ServedTranscription, JsonMap), Box<Failed>> {
    call.pre_call(data).await?;
    let Some(model) = text_field(data, "model") else {
        return Err(call.fail(AudioFailure::Other(generic_failure(
            String::from("the transcription request has no model"),
            None,
            None,
            None,
            None,
        ))));
    };
    let calls = &call.state.calls;
    let (mut served, hidden) = if let Some(server) = calls.server() {
        call.route(server, data, Some(processed))
            .await
            .and_then(Routed::transcript)
            .map_err(|failure| call.fail(failure))?
    } else {
        let response = calls
            .transcription(TranscriptionCallInput {
                model,
                data,
                upload: &processed,
            })
            .await
            .map_err(|failure| call.fail(failure))?;
        (response, JsonMap::new())
    };
    served.merge_applied_guardrails(data);
    Ok((served, hidden))
}
async fn successful_response(
    (mut served, hidden): (ServedTranscription, JsonMap),
    call: &AudioCall<'_>,
    data: &JsonObject,
) -> Response {
    let sections = &call.state.config.sections;
    let target = ServedTarget {
        hidden,
        call_id: &call.call_id,
        model_id: &served.model_id,
        api_base: &served.api_base,
        cache_key: served.cache_key.as_deref(),
    };
    let additional = additional_headers(&served.additional_headers);
    let mut response_headers = success_headers(
        sections.detailed_timing,
        key_view(call.caller.auth.as_ref()),
        target,
        data,
        additional,
    );
    // LiteLLM's duration model serializes even whole seconds as a float.
    if let Some(usage) = served.response.extra.get_mut("usage")
        && usage.get("type").and_then(JsonValue::as_str) == Some("duration")
        && let Some(seconds) = usage.get_mut("seconds")
        && let Some(value) = seconds.as_f64()
    {
        *seconds = JsonValue::from(value);
    }
    let answer = serde_json::to_value(&served.response).unwrap_or_default();
    call.served(data, &answer, &mut response_headers).await;
    let mut response = (StatusCode::OK, AxumJson(served.response)).into_response();
    response.headers_mut().extend(response_headers);
    response
}
fn additional_headers(headers: &AdditionalHeaders) -> Vec<(String, JsonValue)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.clone(),
                serde_json::to_value(value).unwrap_or_default(),
            )
        })
        .collect()
}
pub(super) fn filename_check(filename: Option<&str>) -> Result<(), AudioFailure> {
    if filename.is_some() {
        return Ok(());
    }
    Err(AudioFailure::Proxy(generic_failure(
        String::from("File name is None. Please check your file name"),
        Some(String::from("bad_request")),
        Some(String::from(FILE_FIELD)),
        Some(400),
        None,
    )))
}
