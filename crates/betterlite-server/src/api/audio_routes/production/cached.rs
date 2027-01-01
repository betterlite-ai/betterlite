use std::sync::{Arc, Mutex, PoisonError};

use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::AudioFile;
use betterlite_openai::api::audio_file_input::hashing::get_audio_file_content_hash;
use betterlite_openai::api::transcription_contract::TranscriptionResponse;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::calls::{ServedTranscription, TranscriptionCallInput};
use super::super::upload::NoFiles;
use super::support::lend;
use super::{AudioContext, ProviderCall};
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::AnswerShape;
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget};
use crate::app::inference::response_cache::{CacheStepSlot, Found, cache_step};
use crate::state::ServerState;

mod tests;

const METADATA: &str = "metadata";
const MODEL_INFO: &str = "model_info";

// what atranscription's client decorator found before the provider call
pub(super) enum Lookup {
    Hit(Box<ServedTranscription>),
    Call(Option<Box<CacheAttempt>>),
}

// a hit answers from B4302's TranscriptionResponse; anything else calls the provider with the attempt that stores the answer
pub(super) async fn lookup<Context: AudioContext>(
    provider: &ProviderCall<'_, Context>,
    server: Option<&ServerState>,
    deployment: &ChatDeployment,
    call: &TranscriptionCallInput<'_>,
) -> Lookup {
    let Some(mut attempt) = transcription_attempt(provider.cache, server, deployment, call).await
    else {
        return Lookup::Call(None);
    };
    let found = found_on(&mut attempt, provider, server).await;
    let Found::Hit { answer, cache_key } = found else {
        return Lookup::Call(Some(attempt));
    };
    let AnswerShape::Body(body) = answer.shape else {
        return Lookup::Call(Some(attempt));
    };
    match served(body, deployment, cache_key, provider) {
        Ok(hit) => Lookup::Hit(Box::new(hit)),
        Err(error) => {
            tracing::warn!(%error, "the cached transcription could not be read");
            Lookup::Call(Some(attempt))
        }
    }
}

// _async_get_cache records a hit on the call's own object, lent out around the read and put back after it
async fn found_on<Context: AudioContext>(
    attempt: &mut CacheAttempt,
    provider: &ProviderCall<'_, Context>,
    server: Option<&ServerState>,
) -> Found {
    let blanked = server.map(|live| lend(&live.executor.redactor, provider.logging));
    let held = blanked
        .transpose()
        .inspect_err(|error| tracing::warn!(%error, "the transcription lookup lent no state"))
        .ok()
        .flatten();
    // the hit rewrites model_info from the formed kwargs, which carry none, so the picked deployment's is kept
    let stamped = held
        .as_ref()
        .and_then(|state| state.litellm_params.get(MODEL_INFO).cloned());
    let lent = held.map(|state| Arc::new(Mutex::new(state)));
    attempt.logging.clone_from(&lent);
    let found = attempt.found().await;
    attempt.logging = None;
    let Some(back) = lent.and_then(Arc::into_inner) else {
        return found;
    };
    let mut state = back.into_inner().unwrap_or_else(PoisonError::into_inner);
    if let (Found::Hit { .. }, Some(info)) = (&found, stamped) {
        state.litellm_params.insert(MODEL_INFO.to_owned(), info);
        let params = Json::Object(state.litellm_params.clone());
        state
            .model_call_details
            .insert("litellm_params".to_owned(), params);
    }
    *provider
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = state;
    found
}

async fn transcription_attempt(
    slot: &CacheStepSlot,
    server: Option<&ServerState>,
    deployment: &ChatDeployment,
    call: &TranscriptionCallInput<'_>,
) -> Option<Box<CacheAttempt>> {
    let step = cache_step(slot, server?).await?;
    let data = keyed_data(call)?;
    step.begin(AttemptInput {
        call_type: CachingSupportedCallType::Atranscription,
        target: CallTarget::Routed(deployment),
        data: &data,
        logging: None,
    })
}

// the router passes the upload as file, and function_setup puts its content hash in metadata.file_checksum
fn keyed_data(call: &TranscriptionCallInput<'_>) -> Option<JsonMap> {
    let JsonValue::Object(mut data) = serde_json::to_value(call.data).ok()? else {
        return None;
    };
    // the key reads the checksum ahead of the name, so the name alone never keys an upload
    let file = JsonValue::String(call.upload.filename.clone());
    data.insert("file".to_owned(), file);
    let mut upload = AudioFile::Bytes(&call.upload.file_content);
    let checksum = JsonValue::String(get_audio_file_content_hash(&mut upload, &NoFiles));
    match data.get_mut(METADATA) {
        Some(JsonValue::Object(metadata)) => {
            metadata.insert("file_checksum".to_owned(), checksum);
        }
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | None => {
            let mut metadata = JsonMap::new();
            metadata.insert("file_checksum".to_owned(), checksum);
            data.insert(METADATA.to_owned(), JsonValue::Object(metadata));
        }
    }
    Some(data)
}

// the hit goes out with the deployment's headers, as every answer of the route does, and no provider headers
fn served<Context: AudioContext>(
    body: JsonObject,
    deployment: &ChatDeployment,
    cache_key: Option<String>,
    provider: &ProviderCall<'_, Context>,
) -> Result<ServedTranscription, serde_json::Error> {
    let response = serde_json::to_value(Json::Object(body))
        .and_then(serde_json::from_value::<TranscriptionResponse>)?;
    Ok(ServedTranscription {
        response,
        additional_headers: AdditionalHeaders::new(),
        model_id: deployment.model_id.clone(),
        api_base: provider.reported_base(deployment),
        cache_key,
    })
}

// wrapper_async stores the provider's answer after the call
pub(super) fn store(attempt: Option<&CacheAttempt>, served: &ServedTranscription) {
    let Some(cache) = attempt else {
        return;
    };
    match serde_json::to_value(&served.response).and_then(serde_json::from_value::<Json>) {
        Ok(body) => cache.store(&CacheableResult::Transcription(body)),
        Err(error) => tracing::warn!(%error, "the answer was not stored in the response cache"),
    }
}
