#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use indexmap::IndexMap;
use tokio::sync::OnceCell;

use super::{Lookup, lookup, store};
use crate::api::audio_routes::calls::{ServedTranscription, TranscriptionCallInput};
use crate::api::audio_routes::production::ProviderCall;
use crate::app::inference::attempt_logging::own_call::tests::{cache_locally, cache_written};
use crate::app::inference::response_cache::CacheStepSlot;
use crate::routes::tests::state_for;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;

const WHISPER: &str = "model_list:
  - model_name: whisper
    model_info: {id: picked}
    litellm_params: {model: openai/whisper-1, api_key: key, api_base: 'http://127.0.0.1:1/v1'}";

// the id litellm_params.model_info carries in the state and in the details the callbacks read
fn picked_ids(slot: &Mutex<LoggingState>) -> [Option<String>; 2] {
    let state = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let id = |params: Option<&IndexMap<String, Json>>| match params?.get("model_info")? {
        Json::Object(info) => match info.get("id")? {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        },
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    };
    let details = match state.model_call_details.get("litellm_params") {
        Some(Json::Object(params)) => Some(params),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    [id(Some(&state.litellm_params)), id(details)]
}

// the repeated upload's hit writes its read on the call's own state and keeps the deployment the router picked
#[tokio::test(flavor = "multi_thread")]
async fn lookup_a_repeated_upload_keeps_the_picked_deployment_id() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(WHISPER)
    .unwrap();
    let state = state_for(&config);
    // the router the cache installs forms caching: true, as cache_responses does
    cache_locally(&state, true);
    let deployment = state.executor.deployments[0].clone();
    let redactor = &state.executor.redactor;
    let model = &deployment.litellm_model;
    let mut stamped =
        logging_state(redactor, "atranscription", model, "", &IndexMap::new()).unwrap();
    let info = JsonObject::from([("id".to_owned(), Json::Text("picked".to_owned()))]);
    stamped
        .litellm_params
        .insert("model_info".to_owned(), Json::Object(info));
    let slot = Mutex::new(stamped);
    let mint = vertex_credential_cache(&state);
    let cache = CacheStepSlot::default();
    let provider = ProviderCall {
        executor: state.as_ref(),
        vertex_mint: &mint,
        cache: &cache,
        headers: OnceCell::new(),
        completion: OnceCell::new(),
        index: None,
        shared_base: false,
        logging: &slot,
    };
    let upload = ProcessedAudioFile {
        file_content: b"RIFF-wav".to_vec(),
        filename: "clip.wav".to_owned(),
        content_type: "audio/wav".to_owned(),
    };
    let data: JsonObject = serde_json::from_str(r#"{"model":"whisper-1"}"#).unwrap();
    let call = TranscriptionCallInput {
        model,
        data: &data,
        upload: &upload,
    };
    let Lookup::Call(Some(attempt)) = lookup(&provider, Some(&state), &deployment, &call).await
    else {
        panic!("the first upload misses and keeps its attempt");
    };
    let served = ServedTranscription {
        response: serde_json::from_str(r#"{"text":"hello"}"#).unwrap(),
        additional_headers: AdditionalHeaders::new(),
        model_id: deployment.model_id.clone(),
        api_base: String::new(),
        cache_key: None,
    };
    store(Some(attempt.as_ref()), &served);
    cache_written(&state).await;
    let Lookup::Hit(_hit) = lookup(&provider, Some(&state), &deployment, &call).await else {
        panic!("the repeated upload reads the stored answer");
    };
    let picked = Some("picked".to_owned());
    assert_eq!(picked_ids(&slot), [picked.clone(), picked]);
}
