use betterlite_core::api::speech_call::service::OpenAiSpeech;
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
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
use betterlite_openai::transcription::transport::TranscriptionTransport;
use indexmap::IndexMap;
use secrecy::SecretString;
use std::ptr;
use uuid::Uuid;

use super::{
    ConnectionBase, connection_base, speech_failure, transcription, transcription_failure,
};
use crate::api::audio_routes::calls::{
    AudioCallType, AudioFailure, ServedTranscription, TranscriptionCallInput, generic_failure,
};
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

pub(super) async fn connection(
    deployment: &ChatDeployment,
    state: Option<&ServerState>,
    index: Option<usize>,
    kind: AudioCallType,
    request_key: Option<&SecretString>,
) -> Result<ConnectionBase, AudioFailure> {
    let mut base = connection_base(deployment);
    let Some(server) = state else {
        return Ok(base);
    };
    declared(server, index, &mut base);
    let url = base.api_base.as_deref();
    let key = request_key.or(base.api_key.as_ref());
    let sections = &server.config.sections;
    let secrets = &server.shared.live_secrets;
    let failure = |message| AudioFailure::Other(generic_failure(message, None, None, None, None));
    match kind {
        AudioCallType::Speech => {
            let settings = &sections.speech_call;
            let config = OpenAiSpeech::openai_config(url, key, [None, None], settings, secrets)
                .await
                .map_err(|error| failure(error.to_string()))?;
            base.api_base = Some(config.api_base);
            base.api_key = Some(config.api_key);
            base.organization = config.organization;
            base.project = config.project;
        }
        AudioCallType::Transcription => {
            let settings = &sections.transcription_call;
            let config = openai_credentials("openai", url, key, settings, secrets)
                .await
                .map_err(|error| failure(error.to_string()))?;
            base.api_base = Some(config.api_base);
            base.api_key = config.api_key;
        }
    }
    Ok(base)
}

pub(super) async fn run_speech(
    request: SpeechRequest<'_>,
    base: ConnectionBase,
    executor: &ChatExecutor,
) -> Result<SpeechResponse, AudioFailure> {
    let mut logger = SilentSpeechLogger;
    let future = audio_speech(
        SpeechCall {
            request,
            connection: SpeechConnection {
                api_key: base.api_key,
                api_base: base.api_base,
                timeout: base.timeout,
                max_retries: base.max_retries,
                organization: base.organization,
                project: base.project,
                environment_organization: None,
                environment_project: None,
                client: None,
                shared_session: None,
            },
            aspeech: true,
        },
        &mut logger,
        &executor.client,
    )
    .map_err(speech_failure)?;
    future.await.map_err(speech_failure)
}

fn transcription_request<'model>(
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
    state: Option<&ServerState>,
    deployment: &ChatDeployment,
    model: &str,
    call: TranscriptionCallInput<'_>,
) -> Result<ServedTranscription, AudioFailure> {
    let request = transcription_request(model, &call);
    let rows = &executor.deployments;
    let index = rows.iter().position(|row| ptr::addr_eq(row, deployment));
    let base = connection(deployment, state, index, AudioCallType::Transcription, None).await?;
    let exchange = TranscriptionCall {
        input: call.upload.filename.clone(),
        file: call.upload,
        connection: TranscriptionConnection {
            api_key: base.api_key,
            environment_api_key: None,
            api_base: base.api_base,
            timeout: base.timeout,
            max_retries: base.max_retries,
            shared_session: None,
        },
        boundary: Uuid::new_v4(),
    };
    let mut logger = SilentTranscriptionLogger;
    let (outbound, pending) =
        audio_transcriptions(&exchange, &request, &mut logger).map_err(transcription_failure)?;
    let sent = TranscriptionTransport::send(&executor.client, outbound).await;
    let reply = finish_transcription(pending, sent, &mut logger).map_err(transcription_failure)?;
    transcription::served(
        TranscriptionAnswer::Reply(Box::new(TranscriptionProviderReply {
            response: reply.response,
            provider_headers: reply.provider_headers,
        })),
        deployment,
    )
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
