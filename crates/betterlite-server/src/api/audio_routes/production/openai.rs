use super::ProviderCall;
use betterlite_core::api::runway::tasks::poll::TaskTransport;
use betterlite_core::api::runway::video_lifecycle::artifact::ArtifactTransport;
use betterlite_core::api::speech_call::service::OpenAiSpeech;
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_core::api::transcription_call::plan::openai_credentials;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::ProviderIdentity;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::files::transport::StreamReply;
use betterlite_openai::speech::call::{SpeechCall, audio_speech};
use betterlite_openai::speech::client::SpeechConnection;
use betterlite_openai::speech::logging::{SpeechLogRecord, SpeechLogger};
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::speech::result::{SpeechResponse, SpeechTransport};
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
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::{Mutex, PoisonError};
use tokio::sync::OnceCell;
use url::Url;
use uuid::Uuid;

use super::support::AudioContext;
use super::{
    ConnectionBase, OPENAI_MAX_RETRIES, connection_base, speech_failure, transcription,
    transcription_failure,
};
use crate::api::audio_routes::calls::{
    AudioFailure, ServedTranscription, SpeechCallInput, TranscriptionCallInput, generic_failure,
};
use crate::state::ServerState;

enum Endpoint<'call> {
    Speech([Option<&'call str>; 2]),
    Transcription,
}

// Chat deployments include startup defaults. Only borrow the sanitized URL for an explicit base.
fn declared<'call>(
    deployment: &'call ChatDeployment,
    server: &'call ServerState,
    index: Option<usize>,
    request_key: Option<&'call SecretString>,
) -> (Option<&'call str>, Option<&'call SecretString>) {
    let params = index
        .and_then(|position| server.config.model_list.get(position))
        .map(|entry| &entry.litellm_params);
    if index.is_none() {
        let base = (!deployment.api_base.is_empty()).then_some(deployment.api_base.as_str());
        return (base, request_key.or(deployment.api_key.as_ref()));
    }
    let url = params
        .and_then(|row| row.api_base.as_deref())
        .is_some_and(|base| !base.is_empty())
        .then_some(deployment.api_base.as_str());
    let key = request_key
        .filter(|value| !value.expose_secret().is_empty())
        .or_else(|| params?.api_key.as_ref());
    (url, key)
}

async fn connection(
    deployment: &ChatDeployment,
    state: Option<&ServerState>,
    index: Option<usize>,
    endpoint: Endpoint<'_>,
    request_key: Option<&SecretString>,
) -> Result<ConnectionBase, AudioFailure> {
    let Some(server) = state else {
        return Ok(connection_base(deployment));
    };
    let (url, key) = declared(deployment, server, index, request_key);
    let sections = &server.config.sections;
    let secrets = &server.shared.live_secrets;
    let failure = |message| AudioFailure::Other(generic_failure(message, None, None, None, None));
    let (api_base, api_key, organization, project) = match endpoint {
        Endpoint::Speech(scopes) => {
            let settings = &sections.speech_call;
            let config = OpenAiSpeech::openai_config(url, key, scopes, settings, secrets)
                .await
                .map_err(|error| failure(error.to_string()))?;
            (
                Some(config.api_base),
                config.api_key,
                config.organization,
                config.project,
            )
        }
        Endpoint::Transcription => {
            let settings = &sections.transcription_call;
            let provider = ProviderIdentity::Known(ProviderId::Openai);
            let config = openai_credentials(&provider, url, key, settings, secrets)
                .await
                .map_err(|error| failure(error.to_string()))?;
            (config.api_base, config.api_key, config.organization, None)
        }
    };
    Ok(ConnectionBase {
        api_base,
        api_key,
        organization,
        project,
        timeout: deployment.timeout,
        max_retries: OPENAI_MAX_RETRIES,
    })
}

pub(super) async fn run_speech<Context>(
    provider: &ProviderCall<'_, Context>,
    request: SpeechRequest<'_>,
    deployment: &ChatDeployment,
    index: Option<usize>,
    call: &SpeechCallInput<'_>,
) -> Result<(SpeechResponse, Option<String>), AudioFailure>
where
    Context: AudioContext,
{
    let (executor, state) = provider.executor.resources();
    let key = call.api_key.as_ref();
    let scopes = [call.organization.as_deref(), call.project.as_deref()];
    let base = connection(deployment, state, index, Endpoint::Speech(scopes), key).await?;
    let used = base.api_base.clone();
    let mut logger = SilentSpeechLogger;
    let observed = Observed(&executor.client, &provider.headers, Mutex::default());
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
        &observed,
    )
    .map_err(speech_failure)?;
    Ok((future.await.map_err(speech_failure)?, used))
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
    TranscriptionRequest {
        model,
        family: Some(family),
        optional_params: map_openai_params(family, call.data),
        atranscription: true,
    }
}

pub(super) async fn serve_transcription<Context>(
    provider: &ProviderCall<'_, Context>,
    deployment: &ChatDeployment,
    model: &str,
    call: TranscriptionCallInput<'_>,
    key: Option<&SecretString>,
) -> Result<ServedTranscription, AudioFailure>
where
    Context: AudioContext,
{
    let (executor, state) = provider.executor.resources();
    let request = transcription_request(model, &call);
    let index = provider.index;
    let base = connection(deployment, state, index, Endpoint::Transcription, key).await?;
    let used = base.api_base.clone();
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
    let reply = run_transcription(executor, &exchange, &request, &provider.headers).await?;
    let mut served = transcription::served(
        TranscriptionAnswer::Reply(Box::new(TranscriptionProviderReply {
            response: reply.response,
            provider_headers: reply.provider_headers,
        })),
        deployment,
    )?;
    served.api_base = used.unwrap_or(served.api_base);
    Ok(served)
}

pub(super) async fn run_transcription(
    executor: &ChatExecutor,
    exchange: &TranscriptionCall<'_>,
    request: &TranscriptionRequest<'_>,
    headers: &OnceCell<ResponseHeaders>,
) -> Result<TranscriptionReply, AudioFailure> {
    let mut logger = SilentTranscriptionLogger;
    let (outbound, pending) =
        audio_transcriptions(exchange, request, &mut logger).map_err(transcription_failure)?;
    let sent = TranscriptionTransport::send(&executor.client, outbound).await;
    if let Ok(response) = &sent {
        let _previous = headers.set(ResponseHeaders::from(&response.headers));
    }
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

pub(super) struct Observed<'call, T>(
    pub(super) &'call T,
    pub(super) &'call OnceCell<ResponseHeaders>,
    pub(super) Mutex<Option<ResponseHeaders>>,
);

impl<T> Drop for Observed<'_, T> {
    fn drop(&mut self) {
        let latest = self.2.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(last) = latest.take() {
            let _previous = self.1.set(last);
        }
    }
}

impl<T: SpeechTransport> SpeechTransport for Observed<'_, T> {
    async fn send(&self, request: OutboundRequest) -> Result<StreamReply, TransportError> {
        let reply = self.0.send(request).await?;
        let mut latest = self.2.lock().unwrap_or_else(PoisonError::into_inner);
        *latest = Some(ResponseHeaders::from(&reply.headers));
        Ok(reply)
    }
}

impl<T: TaskTransport + Sync> TaskTransport for Observed<'_, T> {
    async fn get(&self, url: Url, headers: HeaderMap) -> Result<UpstreamResponse, TransportError> {
        let reply = self.0.get(url, headers).await?;
        let mut latest = self.2.lock().unwrap_or_else(PoisonError::into_inner);
        *latest = Some(ResponseHeaders::from(&reply.headers));
        Ok(reply)
    }
}

impl<T: ArtifactTransport> ArtifactTransport for Observed<'_, T> {
    async fn fetch(
        &self,
        request: OutboundRequest,
        max_bytes: usize,
    ) -> Result<UpstreamResponse, TransportError> {
        let reply = self.0.fetch(request, max_bytes).await?;
        let mut latest = self.2.lock().unwrap_or_else(PoisonError::into_inner);
        *latest = Some(ResponseHeaders::from(&reply.headers));
        Ok(reply)
    }
}
