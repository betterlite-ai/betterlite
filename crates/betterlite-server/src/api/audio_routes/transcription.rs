use super::AudioState;
use super::calls::{
    AudioCallType, AudioFailure, ServedTranscription, TranscriptionCallInput, generic_failure,
    text_field,
};
use super::headers::{ServedTarget, key_view, request_call_id, success_headers};
use super::render;
use super::transcription_form::{
    FILE_FIELD, check_upload_size, file_upload, parse_form, transcription_data, validation_response,
};
use super::upload::{NamedUpload, NoFiles};
use crate::auth::auth_identity::AuthContext;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_form::values::UploadFile;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::{AudioFile, ProcessedAudioFile, process_audio_file};
use std::sync::Arc;
pub(super) async fn transcription(
    State(state): State<AudioState>,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let identity = caller.as_ref().map(|Extension(context)| context);
    let include_call_id = state
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let call_id = request_call_id(&headers);
    let (mut data, upload) = match prepare_request(&state, &headers, &body, identity, &call_id) {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    let (mut named, processed) = match open_upload(&state, &upload, &call_id, include_call_id) {
        Ok(opened) => opened,
        Err(response) => return *response,
    };
    let outcome = provider_call(&state, &mut data, &processed, &call_id).await;
    named.close();
    let served = match outcome {
        Ok(served) => served,
        Err(failure) => {
            return render::failure(
                AudioCallType::Transcription,
                failure,
                &call_id,
                include_call_id,
            );
        }
    };
    successful_response(served, &state, identity, &data, &call_id).await
}
fn prepare_request(
    state: &AudioState,
    headers: &HeaderMap,
    body: &Bytes,
    caller: Option<&AuthContext>,
    call_id: &str,
) -> Result<(JsonObject, UploadFile), Box<Response>> {
    let include_call_id = state
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let fields = parse_form(headers, body, call_id, include_call_id)?;
    let Some(upload) = file_upload(&fields) else {
        return Err(Box::new(validation_response()));
    };
    if let Err(failure) = filename_check(Some(upload.filename.as_str())) {
        return Err(Box::new(render::failure(
            AudioCallType::Transcription,
            failure,
            call_id,
            include_call_id,
        )));
    }
    let mut data = transcription_data(
        &fields,
        &state.config,
        state.user_model.as_deref(),
        caller,
        call_id,
    );
    check_upload_size(&mut data, upload, &state.config, call_id, include_call_id)?;
    Ok((data, upload.clone()))
}
fn open_upload(
    state: &AudioState,
    upload: &UploadFile,
    call_id: &str,
    include_call_id: bool,
) -> Result<(NamedUpload, ProcessedAudioFile), Box<Response>> {
    let mut named = NamedUpload::new(
        upload.filename.clone(),
        upload.content.clone(),
        Arc::clone(&state.upload_closes),
    );
    match process_audio_file(AudioFile::Stream(&mut named), &NoFiles) {
        Ok(processed) => Ok((named, processed)),
        Err(error) => {
            named.close();
            let failure =
                AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None));
            Err(Box::new(render::failure(
                AudioCallType::Transcription,
                failure,
                call_id,
                include_call_id,
            )))
        }
    }
}
async fn provider_call(
    state: &AudioState,
    data: &mut JsonObject,
    processed: &ProcessedAudioFile,
    call_id: &str,
) -> Result<ServedTranscription, AudioFailure> {
    if let Some(hooks) = state.hooks.as_ref() {
        hooks
            .pre_call(AudioCallType::Transcription, data, call_id)
            .await?;
    }
    let Some(model) = text_field(data, "model") else {
        return Err(AudioFailure::Other(generic_failure(
            String::from("the transcription request has no model"),
            None,
            None,
            None,
            None,
        )));
    };
    state
        .calls
        .transcription(TranscriptionCallInput {
            model,
            data,
            upload: processed,
        })
        .await
}
async fn successful_response(
    served: ServedTranscription,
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
        cache_key: served.cache_key.as_deref(),
    };
    let additional = additional_headers(&served.additional_headers);
    let mut response_headers = success_headers(
        sections.detailed_timing,
        key_view(caller),
        &target,
        data,
        additional,
    );
    if let Err(failure) = extend_callback_headers(&mut response_headers, state, data).await {
        return render::failure(
            AudioCallType::Transcription,
            failure,
            call_id,
            include_call_id,
        );
    }
    let mut response = (StatusCode::OK, Json(served.response)).into_response();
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
async fn extend_callback_headers(
    response_headers: &mut HeaderMap,
    state: &AudioState,
    data: &JsonObject,
) -> Result<(), AudioFailure> {
    let Some(hooks) = state.hooks.as_ref() else {
        return Ok(());
    };
    match hooks
        .response_headers(AudioCallType::Transcription, data)
        .await
    {
        Ok(callback) => {
            response_headers.extend(callback);
            Ok(())
        }
        Err(failure) => Err(failure),
    }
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
