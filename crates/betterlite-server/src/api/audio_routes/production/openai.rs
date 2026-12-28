use betterlite_core::api::speech_call::service::OpenAiSpeech;
use betterlite_core::api::transcription_call::plan::openai_credentials;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::speech::call::{SpeechCall, audio_speech};
use betterlite_openai::speech::client::SpeechConnection;
use betterlite_openai::speech::logging::{SpeechLogRecord, SpeechLogger};
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_openai::transcription::call::{
    TranscriptionCall, TranscriptionRequest, audio_transcriptions, finish_transcription,
};
use betterlite_openai::transcription::client::TranscriptionConnection;
use betterlite_openai::transcription::config::{TranscriptionFamily, map_openai_params};
use betterlite_openai::transcription::logging::{
    TranscriptionLogger, TranscriptionPostCall, TranscriptionPreCall,
};
use betterlite_openai::transcription::reply::TranscriptionReply;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::{ConnectionBase, connection_base, speech_failure, transcription_failure};
use crate::api::audio_routes::calls::{AudioFailure, TranscriptionCallInput, generic_failure};
use crate::state::ServerState;

// Chat deployments already contain startup defaults. Only the explicitly configured tiers can skip a live read.
fn declared(state: &ServerState, index: Option<usize>, base: &mut ConnectionBase) {
    if let Some(entry) = index.and_then(|position| state.config.model_list.get(position)) {
        let params = &entry.litellm_params;
        if params.api_base.as_deref().is_none_or(str::is_empty) {
            base.api_base = None;
        }
        base.api_key.clone_from(&params.api_key);
    }
}

pub(super) async fn speech_connection(
    deployment: &ChatDeployment,
    state: Option<&ServerState>,
    index: Option<usize>,
    key: Option<&SecretString>,
) -> Result<SpeechConnection, AudioFailure> {
    let mut base = connection_base(deployment);
    let (organization, project) = if let Some(server) = state {
        declared(server, index, &mut base);
        let config = OpenAiSpeech::openai_config(
            base.api_base.as_deref(),
            key.or(base.api_key.as_ref()),
            [None, None],
            &server.config.sections.speech_call,
            &server.shared.live_secrets,
        )
        .await
        .map_err(|error| {
            AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
        })?;
        base.api_base = Some(config.api_base);
        base.api_key = Some(config.api_key);
        (config.organization, config.project)
    } else {
        (deployment.organization.clone(), None)
    };
    Ok(SpeechConnection {
        api_key: base.api_key,
        api_base: base.api_base,
        timeout: base.timeout,
        max_retries: base.max_retries,
        organization,
        project,
        environment_organization: None,
        environment_project: None,
        client: None,
        shared_session: None,
    })
}

pub(super) async fn transcription_connection(
    deployment: &ChatDeployment,
    state: Option<&ServerState>,
    index: Option<usize>,
) -> Result<TranscriptionConnection, AudioFailure> {
    let mut base = connection_base(deployment);
    if let Some(server) = state {
        declared(server, index, &mut base);
        let config = openai_credentials(
            "openai",
            base.api_base.as_deref(),
            base.api_key.as_ref(),
            &server.config.sections.transcription_call,
            &server.shared.live_secrets,
        )
        .await
        .map_err(|error| {
            AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
        })?;
        base.api_base = Some(config.api_base);
        base.api_key = config.api_key;
    }
    Ok(TranscriptionConnection {
        api_key: base.api_key,
        environment_api_key: None,
        api_base: base.api_base,
        timeout: base.timeout,
        max_retries: base.max_retries,
        shared_session: None,
    })
}
pub(super) async fn run_speech(
    request: SpeechRequest<'_>,
    connection: SpeechConnection,
    executor: &ChatExecutor,
) -> Result<SpeechResponse, AudioFailure> {
    let mut logger = SilentSpeechLogger;
    let future = audio_speech(
        SpeechCall {
            request,
            connection,
            aspeech: true,
        },
        &mut logger,
        &executor.client,
    )
    .map_err(speech_failure)?;
    future.await.map_err(speech_failure)
}
pub(super) fn transcription_request<'model>(
    model: &'model str,
    call: &TranscriptionCallInput<'_>,
) -> TranscriptionRequest<'model> {
    let family = if model.contains("gpt-4o") {
        TranscriptionFamily::Gpt
    } else {
        TranscriptionFamily::Whisper
    };
    let mut params = call.data.clone();
    params.shift_remove("model");
    TranscriptionRequest {
        model,
        family: Some(family),
        optional_params: map_openai_params(family, &params),
        atranscription: true,
    }
}
pub(super) async fn run_transcription(
    executor: &ChatExecutor,
    exchange: &TranscriptionCall<'_>,
    request: &TranscriptionRequest<'_>,
) -> Result<TranscriptionReply, AudioFailure> {
    let mut logger = SilentTranscriptionLogger;
    let (outbound, pending) =
        audio_transcriptions(exchange, request, &mut logger).map_err(transcription_failure)?;
    let sent = TranscriptionTransport::send(&executor.client, outbound).await;
    finish_transcription(pending, sent, &mut logger).map_err(transcription_failure)
}
struct SilentSpeechLogger;
impl SpeechLogger for SilentSpeechLogger {
    fn pre_call(&mut self, _record: SpeechLogRecord<'_>) -> Result<(), PrePostError> {
        Ok(())
    }
}
struct SilentTranscriptionLogger;
impl TranscriptionLogger for SilentTranscriptionLogger {
    fn pre_call(&mut self, _record: TranscriptionPreCall<'_>) -> Result<(), PrePostError> {
        Ok(())
    }
    fn response_headers(&mut self, _headers: &IndexMap<String, String>) {}
    fn post_call(&mut self, _record: TranscriptionPostCall<'_>) {}
}
