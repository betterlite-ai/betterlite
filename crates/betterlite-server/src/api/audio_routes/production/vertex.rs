use std::sync::PoisonError;

use betterlite_core::api::vertex_media_bindings::SpeechInput;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::vertex_media_dispatch::audio::{Audio, AudioError};
use betterlite_vertex::token_cache::CredentialCache;

use super::ProviderCall;
use super::support::{lend, pre_post_env};
use super::transcription::served;
use crate::api::audio_routes::calls::{
    AudioFailure, ServedSpeech, ServedTranscription, SpeechCallInput, TranscriptionCallInput,
    generic_failure,
};
use crate::state::ServerState;
use betterlite_provider::api::speech_http::error::SpeechError;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;

pub(super) async fn speech<Context>(
    server: &ServerState,
    deployment: &ChatDeployment,
    model: &str,
    call: SpeechCallInput<'_>,
    provider: &ProviderCall<'_, Context>,
) -> Result<ServedSpeech, AudioFailure>
where
    Context: Sync,
{
    let mut lent = lend(&server.executor.redactor, provider.logging).map_err(|error| {
        AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
    })?;
    let env = pre_post_env(server);
    let mut log = LogContext {
        state: &mut lent,
        env: &env,
    };
    let input = SpeechInput {
        model,
        input: call.input,
        voice: call.voice.as_ref(),
        options: &call.options,
        api_key: deployment.api_key.as_ref(),
        client: None,
        aspeech: true,
        timeout: deployment.timeout,
    };
    let snapshot = server.executor.model_cost.load();
    let spoken = bind(server, &snapshot.catalog, deployment, provider.vertex_mint)
        .speech(input, &mut log)
        .await;
    *provider
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = lent;
    let response = spoken.map_err(|error| {
        if let AudioError::Handler(SpeechError::Provider(failure)) = &error {
            let _previous = provider
                .headers
                .set(ResponseHeaders(failure.headers.clone()));
        }
        AudioFailure::Other(error.exception())
    })?;
    Ok(ServedSpeech {
        response_cost: None,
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
