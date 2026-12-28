use betterlite_core::api::vertex_media_bindings::SpeechInput;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::vertex_media_dispatch::audio::{Audio, AudioError};
use betterlite_vertex::token_cache::CredentialCache;

use super::support::{call_logging, pre_post_env};
use super::transcription::served;
use crate::api::audio_routes::calls::{
    AudioFailure, ServedSpeech, ServedTranscription, SpeechCallInput, TranscriptionCallInput,
    generic_failure,
};
use crate::state::ServerState;

pub(super) async fn speech(
    server: &ServerState,
    deployment: &ChatDeployment,
    model: &str,
    call: SpeechCallInput<'_>,
    mint: &CredentialCache,
) -> Result<ServedSpeech, AudioFailure> {
    let mut logging = call_logging(server, "speech", model).map_err(|error| {
        AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
    })?;
    let env = pre_post_env(server);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let voice = SpeechVoice::Name(call.voice.to_owned());
    let input = SpeechInput {
        model,
        input: call.input,
        voice: Some(&voice),
        options: call.options,
        api_key: deployment.api_key.as_ref(),
        client: None,
        aspeech: true,
        timeout: deployment.timeout,
    };
    let snapshot = server.executor.model_cost.load();
    let response = bind(server, &snapshot.catalog, deployment, mint)
        .speech(input, &mut log)
        .await
        .map_err(|error| AudioFailure::Other(AudioError::exception(error)))?;
    Ok(ServedSpeech {
        content_type: response.content_type,
        body: response.body,
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
    })
}

pub(super) async fn transcription(
    audio: &Audio<'_, ProxiedClient>,
    deployment: &ChatDeployment,
    model: &str,
    call: TranscriptionCallInput<'_>,
) -> Result<ServedTranscription, AudioFailure> {
    let pending = audio.transcribe(model, call.data, call.upload, deployment.timeout);
    let reply = pending.await.map_err(AudioError::exception);
    let mut answer = served(reply.map_err(AudioFailure::Other)?, deployment)?;
    answer
        .response
        .extra
        .entry(String::from("usage"))
        .or_insert_with(Default::default);
    Ok(answer)
}

// the caller loads the cost map once per call and holds it while the binding borrows its catalog
pub(super) fn bind<'call>(
    server: &'call ServerState,
    catalog: &'call ModelCatalog,
    deployment: &ChatDeployment,
    mint: &'call CredentialCache,
) -> Audio<'call, ProxiedClient> {
    Audio::bind(
        deployment,
        &server.config.sections.vertex_credential_sources,
        &server.executor.client,
        catalog,
        mint,
    )
}
