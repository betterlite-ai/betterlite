mod cached;
mod guardrails;
mod openai;
pub(crate) mod provider_error;
mod speech;
mod studio;
mod support;
mod transcription;
#[path = "production/upstream/tests.rs"]
pub(crate) mod upstream;
mod vertex;

use self::cached::Lookup;
use self::openai::{run_speech, serve_transcription};
use self::provider_error::client_failure;
use self::support::{AudioContext, has_slug};
use super::calls::{
    AudioCalls, AudioFailure, ServedSpeech, ServedTranscription, SpeechCallInput,
    TranscriptionCallInput, generic_failure,
};
use crate::app::inference::response_cache::CacheStepSlot;
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::speech_call::error::SpeechCallError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::files::error::StatusError;
use betterlite_openai::speech::error::SpeechError;
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::transcription::error::TranscriptionError;
use betterlite_provider::compatible_providers_m_z::audio;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_provider::xai_mistral::audio::Audio;
use betterlite_vertex::token_cache::CredentialCache;
use secrecy::SecretString;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;
const OPENAI_MAX_RETRIES: u32 = 2;
const SPEECH_PROVIDERS: &[&str] = &["elevenlabs", "aws_polly", "mistral"];
const TRANSCRIPTION_PROVIDERS: &[&str] = &[
    "elevenlabs",
    "deepgram",
    "edenai",
    "groq",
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
    async fn speech(&self, mut call: SpeechCallInput<'_>) -> Result<ServedSpeech, AudioFailure> {
        let (executor, state) = self.executor.resources();
        let deployment = pick_deployment(executor, call.model).map_err(call_failure)?;
        let rows = &executor.deployments;
        let index = rows.iter().position(|row| ptr::addr_eq(row, deployment));
        let route = call.route(state, deployment, index)?;
        if route.submission.is_some() {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            return speech::speech(server, call, deployment, index, &route).await;
        }
        if let Some(model) = deployment.litellm_model.strip_prefix("vertex_ai/") {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            return vertex::speech(server, deployment, model, call, &self.vertex_mint).await;
        }
        let voxtral = deployment.litellm_model.strip_prefix("mistral/");
        if let Some(model) = voxtral.or(openai_model(deployment, SPEECH_PROVIDERS)?) {
            let request = SpeechRequest {
                model,
                input: call.input,
                voice: call.named_voice()?,
                options: &call.options,
            };
            let response = if voxtral.is_some() {
                let config = &state.ok_or_else(|| unsupported(deployment))?.config;
                let audio = Audio::bind(&executor.client, &executor.redactor, config, deployment);
                let reply = audio.speak(request).await;
                reply.map_err(|error| AudioFailure::Other(audio.failure(&error)))?
            } else {
                run_speech(self.executor.as_ref(), request, deployment, index, &call).await?
            };
            return Ok(ServedSpeech {
                response_cost: None,
                content_type: response.content_type,
                body: response.body,
                model_id: deployment.model_id.clone(),
                api_base: deployment.api_base.clone(),
            });
        }
        let server = state.ok_or_else(|| unsupported(deployment))?;
        speech::speech(server, call, deployment, index, &route).await
    }
    async fn transcription(
        &self,
        call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure> {
        let key = match call.data.get("api_key") {
            None | Some(Json::Null) => None,
            Some(Json::Text(value)) => Some(SecretString::from(value.as_str())),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(AudioFailure::Other(generic_failure(
                    String::from("the transcription request has an invalid api_key"),
                    Some(String::from("invalid_request_error")),
                    Some(String::from("api_key")),
                    Some(400),
                    None,
                )));
            }
        };
        let (executor, state) = self.executor.resources();
        let deployment = pick_deployment(executor, call.model).map_err(call_failure)?;
        let attempt = match cached::lookup(&self.cache, state, deployment, &call).await {
            Lookup::Hit(cached_response) => return Ok(*cached_response),
            Lookup::Call(attempt) => attempt,
        };
        let data = call.data;
        let mut transcript = self
            .provider_transcription(deployment, call, key.as_ref())
            .await?;
        if let Some(list) = &deployment.request_params.guardrails {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            transcript = guardrails::scan(server, list, data, transcript).await?;
        }
        cached::store(attempt.as_deref(), &transcript);
        Ok(transcript)
    }
}
impl<Context> ProductionCalls<Context> {
    // the provider call atranscription makes for the picked deployment; the bound stays on this private method, as AudioContext is private to production
    async fn provider_transcription(
        &self,
        deployment: &ChatDeployment,
        call: TranscriptionCallInput<'_>,
        key: Option<&SecretString>,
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
        if let Some(model) = openai_model(deployment, TRANSCRIPTION_PROVIDERS)? {
            return serve_transcription(self.executor.as_ref(), deployment, model, call, key).await;
        }
        let server = state.ok_or_else(|| unsupported(deployment))?;
        let explicit = key.filter(|_| has_slug(&deployment.litellm_model, &["edenai"]));
        transcription::transcription(server, call, deployment, explicit).await
    }
}
async fn build_client(
    state: &ServerState,
    tls: TlsPolicy,
    limits: TransportLimits,
    policy: Arc<ProxyPolicy>,
) -> Result<ProxiedClient, AudioFailure> {
    let shared = &state.shared.client;
    // Applying TLS policy can read SSL_CERT_FILE synchronously.
    let mut client = shared
        .tracker
        .spawn_blocking(move || {
            let builder = apply_policy(base_builder(), &tls)?;
            ProxiedClient::build(builder, &policy, limits).map_err(TlsError::Http)
        })
        .await
        .map_err(client_failure)?
        .map_err(client_failure)?;
    client.tracker = shared.tracker.clone();
    client.network_mock = shared.network_mock;
    Ok(client)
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
    pub(super) organization: Option<String>,
    pub(super) project: Option<String>,
    pub(super) timeout: Duration,
    pub(super) max_retries: u32,
}
pub(super) fn connection_base(deployment: &ChatDeployment) -> ConnectionBase {
    let api_base = Some(deployment.api_base.clone()).filter(|base| !base.is_empty());
    ConnectionBase {
        api_key: deployment.api_key.clone(),
        api_base,
        organization: deployment.organization.clone(),
        project: None,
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
    let message = SpeechCallError::from(error).to_string();
    AudioFailure::Other(generic_failure(message, None, None, None, None))
}
fn transcription_failure(error: TranscriptionError) -> AudioFailure {
    if let TranscriptionError::Status(status) = error {
        return status_failure(*status);
    }
    AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
}
