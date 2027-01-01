mod cached;
mod gemini;
mod guardrails;
mod openai;
pub(crate) mod provider_error;
mod speech;
mod studio;
pub(crate) mod support;
mod transcription;
#[path = "production/upstream/tests.rs"]
pub(crate) mod upstream;
mod vertex;

use self::cached::Lookup;
use self::openai::{declared, run_speech, serve_transcription};
use self::support::{AudioContext, has_slug};
use super::calls::{
    AudioFailure, ServedSpeech, ServedTranscription, SpeechCallInput, TranscriptionCallInput,
    generic_failure,
};
use crate::app::inference::response_cache::CacheStepSlot;
use crate::state::ServerState;
use betterlite_core::api::speech_call::error::SpeechCallError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::files::error::StatusError;
use betterlite_openai::speech::error::SpeechError;
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::transcription::error::TranscriptionError;
use betterlite_provider::compatible_providers_m_z::audio;
use betterlite_provider::operation::OperationError;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider as Adapter;
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_provider::xai_mistral::audio::{Audio, AudioError};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_vertex::token_cache::CredentialCache;
use secrecy::SecretString;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;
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
pub(crate) struct ProviderCall<'call, Context> {
    pub(crate) executor: &'call Context,
    pub(crate) vertex_mint: &'call CredentialCache,
    pub(crate) cache: &'call CacheStepSlot,
    pub(crate) headers: OnceCell<ResponseHeaders>,
    pub(crate) completion: OnceCell<Json>,
    pub(crate) index: Option<usize>,
    pub(crate) shared_base: bool,
}

impl<Context: AudioContext> ProviderCall<'_, Context> {
    fn audio_failure(&self, audio: &Audio<'_>, error: &AudioError) -> AudioFailure {
        if let AudioError::Operation(OperationError::Provider { response }) = error {
            let _previous = self.headers.set(ResponseHeaders::from(&response.headers));
        }
        AudioFailure::Other(audio.failure(error))
    }

    // get_api_base reports the call's own base, or the public host for an OpenAI row without one
    fn reported_base(&self, deployment: &ChatDeployment) -> String {
        let (_, state) = self.executor.resources();
        let Some(server) = state else {
            return deployment.api_base.clone();
        };
        let (url, _) = declared(deployment, server, self.index, None);
        url.map_or_else(|| String::from("https://api.openai.com"), str::to_owned)
    }

    pub(crate) async fn speech(
        &self,
        deployment: &ChatDeployment,
        mut call: SpeechCallInput<'_>,
    ) -> Result<ServedSpeech, AudioFailure> {
        let (_, state) = self.executor.resources();
        let route = call.route(state, deployment, self.index, self.shared_base)?;
        if route.submission.is_some() {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            return speech::speech(server, call, deployment, self, &route).await;
        }
        let qualified = match &deployment.provider {
            Provider::OpenAi { .. } => "",
            Provider::Unsupported { model } => model.as_str(),
        };
        if let Some(("vertex_ai" | "vertex_ai_beta", model)) = qualified.split_once('/') {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            if model.contains("gemini") {
                let mut bridged = deployment.clone();
                qualified.clone_into(&mut bridged.litellm_model);
                return speech::speech(server, call, &bridged, self, &route).await;
            }
            return vertex::speech(server, deployment, model, call, self).await;
        }
        let voxtral = qualified.strip_prefix("mistral/");
        if let Some(model) = voxtral.or(openai_model(deployment, SPEECH_PROVIDERS)?) {
            return self
                .direct_speech(deployment, &call, model, voxtral.is_some())
                .await;
        }
        let server = state.ok_or_else(|| unsupported(deployment))?;
        speech::speech(server, call, deployment, self, &route).await
    }

    async fn direct_speech(
        &self,
        deployment: &ChatDeployment,
        call: &SpeechCallInput<'_>,
        model: &str,
        voxtral: bool,
    ) -> Result<ServedSpeech, AudioFailure> {
        let request = SpeechRequest {
            model,
            input: call.input,
            voice: call.named_voice()?,
            options: &call.options,
        };
        let (response, api_base) = if voxtral {
            let (executor, state) = self.executor.resources();
            let server = state.ok_or_else(|| unsupported(deployment))?;
            let audio = Audio::bind(
                &executor.client,
                &executor.redactor,
                &server.config,
                deployment,
                &server.shared.live_secrets,
            );
            let reply = audio.speak(request).await;
            let served = reply.map_err(|error| self.audio_failure(&audio, &error))?;
            (served, deployment.api_base.clone())
        } else {
            let served = run_speech(self, request, deployment, self.index, call).await?;
            (served, self.reported_base(deployment))
        };
        Ok(ServedSpeech {
            response_cost: None,
            content_type: response.content_type,
            body: response.body,
            model_id: deployment.model_id.clone(),
            api_base,
        })
    }

    pub(crate) async fn transcription(
        &self,
        deployment: &ChatDeployment,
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
        let (_, state) = self.executor.resources();
        let attempt = match cached::lookup(self.cache, state, deployment, &call).await {
            Lookup::Hit(mut cached_response) => {
                // the caching handler runs update_response_metadata again on a hit
                if matches!(deployment.provider, Provider::OpenAi { .. }) {
                    cached_response.api_base = self.reported_base(deployment);
                }
                return Ok(*cached_response);
            }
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
    async fn provider_transcription(
        &self,
        deployment: &ChatDeployment,
        call: TranscriptionCallInput<'_>,
        key: Option<&SecretString>,
    ) -> Result<ServedTranscription, AudioFailure> {
        let (executor, state) = self.executor.resources();
        if let Some(model) = deployment.litellm_model.strip_prefix(MODEL_PREFIX) {
            return studio::transcription(executor, deployment, model, &call).await;
        }
        if let Some(model) = deployment.litellm_model.strip_prefix("vertex_ai/") {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            let snapshot = server.executor.model_cost.load();
            let audio = vertex::bind(server, &snapshot.catalog, deployment, self.vertex_mint);
            return vertex::transcription(&audio, deployment, model, call).await;
        }
        if has_slug(&deployment.litellm_model, &["xai", "mistral"]) {
            let server = state.ok_or_else(|| unsupported(deployment))?;
            let audio = Audio::bind(
                &executor.client,
                &executor.redactor,
                &server.config,
                deployment,
                &server.shared.live_secrets,
            );
            let result = audio.transcribe(call.data, call.upload).await;
            let reply = result.map_err(|error| self.audio_failure(&audio, &error))?;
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
            return serve_transcription(self, deployment, model, call, key).await;
        }
        let server = state.ok_or_else(|| unsupported(deployment))?;
        let explicit = key.filter(|_| has_slug(&deployment.litellm_model, &["edenai"]));
        transcription::transcription(server, call, deployment, explicit, &self.headers).await
    }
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
    if !providers.contains(&Adapter::slug(deployment)) {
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
fn status_failure(status: StatusError) -> AudioFailure {
    let mut exception = generic_failure(
        status.message,
        Some(status.error_type.unwrap_or_default()),
        None,
        Some(status.status),
        status.code,
    );
    exception.param = status.param;
    AudioFailure::Other(exception)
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
