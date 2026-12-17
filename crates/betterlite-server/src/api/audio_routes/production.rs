pub(crate) mod provider_error;
mod speech;
mod studio;
mod support;
mod transcription;

use self::support::{
    AudioContext, call_logging, has_slug, pre_post_env, run_speech, transcription_connection,
    transcription_request,
};
use super::calls::{
    AudioCalls, AudioFailure, ServedSpeech, ServedTranscription, SpeechCallInput,
    TranscriptionCallInput, generic_failure,
};
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_core::api::{
    transcription_call::dispatch::{TranscriptionAnswer, TranscriptionProviderReply},
    vertex_media_bindings::SpeechInput,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_models::decisions::Json;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::files::error::StatusError;
use betterlite_openai::speech::{
    client::SpeechConnection, error::SpeechError, request::SpeechRequest,
};
use betterlite_openai::transcription::call::{
    TranscriptionCall, TranscriptionRequest, audio_transcriptions, finish_transcription,
};
use betterlite_openai::transcription::logging::{
    TranscriptionLogger, TranscriptionPostCall, TranscriptionPreCall,
};
use betterlite_openai::transcription::{
    error::TranscriptionError, reply::TranscriptionReply, transport::TranscriptionTransport,
};
use betterlite_provider::compatible_providers_m_z::audio;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_provider::vertex_media_dispatch::audio::{
    Audio as VertexAudio, AudioError as VertexAudioError,
};
use betterlite_provider::xai_mistral::audio::Audio;
use betterlite_vertex::token_cache::CredentialCache;
use indexmap::IndexMap;
use std::sync::Arc;
use uuid::Uuid;
const OPENAI_MAX_RETRIES: u32 = 2;
const SPEECH_PROVIDERS: &[&str] = &["elevenlabs", "aws_polly", "mistral", "vertex_ai"];
const TRANSCRIPTION_PROVIDERS: &[&str] = &[
    "elevenlabs",
    "deepgram",
    "hosted_vllm",
    "nvidia_riva",
    "soniox",
    "watsonx",
];
fn openai_model<'deployment>(
    deployment: &'deployment ChatDeployment,
    providers: &[&str],
) -> Result<Option<&'deployment str>, AudioFailure> {
    if let Provider::OpenAi { model } = &deployment.provider {
        return Ok(Some(model.as_str()));
    }
    if !has_slug(&deployment.litellm_model, providers) {
        return Err(unsupported(deployment));
    }
    Ok(None)
}
pub(crate) fn connection_base(deployment: &ChatDeployment) -> SpeechConnection {
    let api_base = Some(deployment.api_base.clone()).filter(|base| !base.is_empty());
    SpeechConnection {
        api_key: deployment.api_key.clone(),
        api_base,
        timeout: deployment.timeout,
        max_retries: OPENAI_MAX_RETRIES,
        organization: deployment.organization.clone(),
        project: None,
        environment_organization: None,
        environment_project: None,
        client: None,
        shared_session: None,
    }
}
pub(crate) struct ProductionCalls<Context> {
    pub(crate) executor: Arc<Context>,
    pub(crate) vertex_mint: CredentialCache,
}
#[async_trait]
impl<Context: AudioContext> AudioCalls for ProductionCalls<Context> {
    async fn speech(&self, call: SpeechCallInput<'_>) -> Result<ServedSpeech, AudioFailure> {
        let (executor, state) = self.executor.resources();
        let deployment = pick_deployment(executor, call.model).map_err(call_failure)?;
        if let Some(model) = deployment.litellm_model.strip_prefix("vertex_ai/") {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            return vertex_speech(server, deployment, model, call, &self.vertex_mint).await;
        }
        let voxtral = deployment.litellm_model.strip_prefix("mistral/");
        if let Some(model) = voxtral.or(openai_model(deployment, SPEECH_PROVIDERS)?) {
            let request = SpeechRequest {
                model,
                input: call.input,
                voice: call.voice,
                options: call.options,
            };
            let response = if voxtral.is_some() {
                let config = &state.ok_or_else(|| unsupported(deployment))?.config;
                let audio = Audio::bind(&executor.client, &executor.redactor, config, deployment);
                let reply = audio.speak(request).await;
                reply.map_err(|error| AudioFailure::Other(audio.failure(&error)))?
            } else {
                run_speech(request, connection_base(deployment), executor)
                    .await
                    .map_err(speech_failure)?
            };
            return Ok(ServedSpeech {
                content_type: response.content_type,
                body: response.body,
                model_id: deployment.model_id.clone(),
                api_base: deployment.api_base.clone(),
            });
        }
        let server = state.ok_or_else(|| unsupported(deployment))?;
        speech::speech(server, call, deployment).await
    }
    async fn transcription(
        &self,
        call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure> {
        let (executor, state) = self.executor.resources();
        let deployment = pick_deployment(executor, call.model).map_err(call_failure)?;
        if let Some(model) = deployment.litellm_model.strip_prefix(MODEL_PREFIX) {
            return studio::transcription(executor, deployment, model, &call).await;
        }
        if let Some(model) = deployment.litellm_model.strip_prefix("vertex_ai/") {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            let reply = VertexAudio::bind(
                deployment,
                &server.config.sections.vertex_credential_sources,
                &server.executor.client,
                &server.executor.bundled_catalog,
                &self.vertex_mint,
            )
            .transcribe(model, call.data, call.upload, deployment.timeout)
            .await
            .map_err(|error| AudioFailure::Other(VertexAudioError::exception(error)))?;
            let mut served = transcription::served(reply, deployment)?;
            served
                .response
                .extra
                .entry(String::from("usage"))
                .or_insert(Json::Null);
            return Ok(served);
        }
        if has_slug(&deployment.litellm_model, &["xai", "mistral"]) {
            let config = &state.ok_or_else(|| unsupported(deployment))?.config;
            let audio = Audio::bind(&executor.client, &executor.redactor, config, deployment);
            let result = audio.transcribe(call.data, call.upload).await;
            let reply = result.map_err(|error| AudioFailure::Other(audio.failure(&error)))?;
            return transcription::served(reply, deployment);
        }
        if let Some(tag) = audio::select(&deployment.litellm_model, &executor.bundled_catalog) {
            let mut target = Deployment::from_chat(deployment);
            target.regional =
                state.and_then(|server| server.regional_runtime.runtime.as_ref().ok().cloned());
            let answer = audio::dispatch(tag, &target, call.data, call.upload, &executor.client)
                .await
                .map_err(AudioFailure::Other)?;
            return transcription::served(answer, deployment);
        }
        if let Some(model) = openai_model(deployment, TRANSCRIPTION_PROVIDERS)? {
            return openai_transcription(executor, deployment, model, call).await;
        }
        let server = state.ok_or_else(|| unsupported(deployment))?;
        transcription::transcription(server, call, deployment).await
    }
}
async fn vertex_speech(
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
    let response = VertexAudio::bind(
        deployment,
        &server.config.sections.vertex_credential_sources,
        &server.executor.client,
        &server.executor.bundled_catalog,
        mint,
    )
    .speech(input, &mut log)
    .await
    .map_err(|error| AudioFailure::Other(VertexAudioError::exception(error)))?;
    Ok(ServedSpeech {
        content_type: response.content_type,
        body: response.body,
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
    })
}
async fn openai_transcription(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    model: &str,
    call: TranscriptionCallInput<'_>,
) -> Result<ServedTranscription, AudioFailure> {
    let request = transcription_request(model, &call);
    let reply = run_transcription(
        executor,
        &TranscriptionCall {
            input: call.upload.filename.clone(),
            file: call.upload,
            connection: transcription_connection(deployment),
            boundary: Uuid::new_v4(),
        },
        &request,
    )
    .await?;
    transcription::served(
        TranscriptionAnswer::Reply(Box::new(TranscriptionProviderReply {
            response: reply.response,
            provider_headers: reply.provider_headers,
        })),
        deployment,
    )
}
async fn run_transcription(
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
fn unsupported(deployment: &ChatDeployment) -> AudioFailure {
    let model = &deployment.litellm_model;
    let reason = format!("betterlite does not serve {model} audio requests yet");
    AudioFailure::Other(generic_failure(reason, None, None, Some(400), None))
}
fn call_failure(error: ChatError) -> AudioFailure {
    if let ChatError::UnknownModel { model } = error {
        return AudioFailure::Other(generic_failure(
            format!("no model_list entry is named {model}"),
            None,
            Some(String::from("model")),
            Some(400),
            None,
        ));
    }
    AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
}
fn status_failure(status: StatusError) -> AudioFailure {
    AudioFailure::Other(generic_failure(
        status.message,
        status.error_type,
        status.param,
        Some(status.status),
        status.code,
    ))
}
fn speech_failure(error: SpeechError) -> AudioFailure {
    if let SpeechError::Status(status) = error {
        return status_failure(*status);
    }
    AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
}
fn transcription_failure(error: TranscriptionError) -> AudioFailure {
    if let TranscriptionError::Status(status) = error {
        return status_failure(*status);
    }
    AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
}
struct SilentTranscriptionLogger;
impl TranscriptionLogger for SilentTranscriptionLogger {
    fn pre_call(&mut self, _record: TranscriptionPreCall<'_>) -> Result<(), PrePostError> {
        Ok(())
    }
    fn response_headers(&mut self, _headers: &IndexMap<String, String>) {}
    fn post_call(&mut self, _record: TranscriptionPostCall<'_>) {}
}
