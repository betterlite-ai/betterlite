mod cached;
mod openai;
pub(crate) mod provider_error;
mod speech;
mod studio;
mod support;
mod transcription;
mod vertex;

use self::cached::Lookup;
use self::openai::{
    run_speech, run_transcription, speech_connection, transcription_connection,
    transcription_request,
};
use self::support::{AudioContext, has_slug};
use super::calls::{
    AudioCalls, AudioFailure, ServedSpeech, ServedTranscription, SpeechCallInput,
    TranscriptionCallInput, generic_failure,
};
use crate::app::inference::response_cache::CacheStepSlot;
use crate::routing::simple_shuffle::pick_deployment;
use async_trait::async_trait;
use betterlite_config::sections::transcription_call::Settings;
use betterlite_context::media_optional_params::transcription::{
    TranscriptionRequest as ParamRequest, transcription_optional_params,
};
use betterlite_context::non_default_params::mapper::DropPolicy;
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::files::error::StatusError;
use betterlite_openai::groq_stt::GroqSttMapper;
use betterlite_openai::speech::error::SpeechError;
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::transcription::call::{TranscriptionCall, TranscriptionRequest};
use betterlite_openai::transcription::error::TranscriptionError;
use betterlite_provider::compatible_providers_m_z::audio;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_provider::xai_mistral::audio::Audio;
use betterlite_vertex::token_cache::CredentialCache;
use secrecy::SecretString;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
const OPENAI_MAX_RETRIES: u32 = 2;
const SPEECH_PROVIDERS: &[&str] = &["elevenlabs", "aws_polly", "mistral"];
const TRANSCRIPTION_PROVIDERS: &[&str] = &[
    "elevenlabs",
    "deepgram",
    "hosted_vllm",
    "nvidia_riva",
    "soniox",
    "watsonx",
];
pub(crate) struct ProductionCalls<Context> {
    pub(crate) executor: Arc<Context>,
    pub(crate) vertex_mint: CredentialCache,
    // atranscription's response cache, looked up once the call has its deployment
    pub(crate) cache: CacheStepSlot,
}
#[async_trait]
impl<Context: AudioContext> AudioCalls for ProductionCalls<Context> {
    async fn speech(&self, call: SpeechCallInput<'_>) -> Result<ServedSpeech, AudioFailure> {
        let (executor, state) = self.executor.resources();
        let deployment = pick_deployment(executor, call.model).map_err(call_failure)?;
        if let Some(model) = deployment.litellm_model.strip_prefix("vertex_ai/") {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            return vertex::speech(server, deployment, model, call, &self.vertex_mint).await;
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
                run_speech(request, speech_connection(deployment), executor).await?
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
        let attempt = match cached::lookup(&self.cache, state, deployment, &call).await {
            Lookup::Hit(served) => return Ok(*served),
            Lookup::Call(attempt) => attempt,
        };
        let served = self.provider_transcription(deployment, call).await?;
        cached::store(attempt.as_deref(), &served);
        Ok(served)
    }
}
impl<Context> ProductionCalls<Context> {
    // the provider call atranscription makes for the picked deployment; the bound stays on this private method, as AudioContext is private to production
    async fn provider_transcription(
        &self,
        deployment: &ChatDeployment,
        call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure>
    where
        Context: AudioContext,
    {
        let (executor, state) = self.executor.resources();
        if let Some(model) = deployment.litellm_model.strip_prefix(MODEL_PREFIX) {
            return studio::transcription(executor, deployment, model, &call).await;
        }
        if let Some(model) = deployment.litellm_model.strip_prefix("vertex_ai/") {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            let snapshot = server.executor.model_cost.load();
            let audio = vertex::bind(server, &snapshot.catalog, deployment, &self.vertex_mint);
            return vertex::transcription(&audio, deployment, model, call).await;
        }
        if has_slug(&deployment.litellm_model, &["xai", "mistral"]) {
            let config = &state.ok_or_else(|| unsupported(deployment))?.config;
            let audio = Audio::bind(&executor.client, &executor.redactor, config, deployment);
            let result = audio.transcribe(call.data, call.upload).await;
            let reply = result.map_err(|error| AudioFailure::Other(audio.failure(&error)))?;
            return transcription::served(reply, deployment);
        }
        let snapshot = executor.model_cost.load();
        if let Some(tag) = audio::select(&deployment.litellm_model, &snapshot.catalog) {
            let mut target = Deployment::from_chat(deployment);
            target.regional =
                state.and_then(|server| server.regional_runtime.runtime.as_ref().ok().cloned());
            let answer = audio::dispatch(tag, &target, call.data, call.upload, &executor.client)
                .await
                .map_err(AudioFailure::Other)?;
            return transcription::served(answer, deployment);
        }
        if let Some(model) = deployment.litellm_model.strip_prefix("groq/") {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            let settings = &server.config.sections.transcription_call;
            return openai_transcription(executor, deployment, model, call, Some(settings)).await;
        }
        if let Some(model) = openai_model(deployment, TRANSCRIPTION_PROVIDERS)? {
            return openai_transcription(executor, deployment, model, call, None).await;
        }
        let server = state.ok_or_else(|| unsupported(deployment))?;
        transcription::transcription(server, call, deployment).await
    }
}
fn groq_options(
    request: &mut TranscriptionRequest<'_>,
    deployment: &ChatDeployment,
) -> Result<(), AudioFailure> {
    let params = serde_json::to_value(&request.optional_params)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
        })?;
    let mapped = transcription_optional_params(&ParamRequest {
        model: request.model,
        custom_llm_provider: "groq",
        params: &params,
        drop_policy: DropPolicy {
            drop_params: deployment.drop_policy.drop_params,
            litellm_drop_params: deployment.global_drop_params,
        },
        mapper: Some(&GroqSttMapper {
            global_drop_params: deployment.global_drop_params,
        }),
    })
    .map_err(|error| {
        let status = Some(error.status_code());
        let mut failure = generic_failure(error.to_string(), None, None, status, None);
        // UnsupportedParamsError inherits a null param, distinct from a missing attribute.
        failure.param = None;
        AudioFailure::Other(failure)
    })?;
    // Groq filters SDK fields without renaming them. Whisper's default would reinsert a dropped format.
    request
        .optional_params
        .retain(|name, _| mapped.contains_key(name));
    request.family = None;
    Ok(())
}
async fn openai_transcription(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    model: &str,
    call: TranscriptionCallInput<'_>,
    groq: Option<&Settings>,
) -> Result<ServedTranscription, AudioFailure> {
    let mut request = transcription_request(model, &call);
    let mut connection = transcription_connection(deployment);
    if let Some(settings) = groq {
        groq_options(&mut request, deployment)?;
        connection.api_key = connection.api_key.or_else(|| settings.api_key.clone());
    }
    let reply = run_transcription(
        executor,
        &TranscriptionCall {
            input: call.upload.filename.clone(),
            file: call.upload,
            connection,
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
fn openai_model<'deployment>(
    deployment: &'deployment ChatDeployment,
    providers: &[&str],
) -> Result<Option<&'deployment str>, AudioFailure> {
    if let Provider::OpenAi {
        model: provider_model,
    } = &deployment.provider
    {
        return Ok(Some(provider_model.as_str()));
    }
    if !has_slug(&deployment.litellm_model, providers) {
        return Err(unsupported(deployment));
    }
    Ok(None)
}
pub(super) struct ConnectionBase {
    pub(super) api_key: Option<SecretString>,
    pub(super) api_base: Option<String>,
    pub(super) timeout: Duration,
    pub(super) max_retries: u32,
}
pub(super) fn connection_base(deployment: &ChatDeployment) -> ConnectionBase {
    let api_base = Some(deployment.api_base.clone()).filter(|base| !base.is_empty());
    ConnectionBase {
        api_key: deployment.api_key.clone(),
        api_base,
        timeout: deployment.timeout,
        max_retries: OPENAI_MAX_RETRIES,
    }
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
