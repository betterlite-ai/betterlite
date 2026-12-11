use super::calls::{
    AudioCalls, AudioFailure, ServedSpeech, ServedTranscription, SpeechCallInput,
    TranscriptionCallInput, generic_failure,
};
use crate::routing::simple_shuffle::pick_deployment;
use async_trait::async_trait;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::files::error::StatusError;
use betterlite_openai::speech::call::{SpeechCall, audio_speech};
use betterlite_openai::speech::client::SpeechConnection;
use betterlite_openai::speech::error::SpeechError;
use betterlite_openai::speech::logging::{SpeechLogRecord, SpeechLogger};
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_openai::transcription::call::{
    TranscriptionCall, TranscriptionRequest, audio_transcriptions, finish_transcription,
};
use betterlite_openai::transcription::client::TranscriptionConnection;
use betterlite_openai::transcription::config::{TranscriptionFamily, map_openai_params};
use betterlite_openai::transcription::error::TranscriptionError;
use betterlite_openai::transcription::logging::{
    TranscriptionLogger, TranscriptionPostCall, TranscriptionPreCall,
};
use betterlite_openai::transcription::reply::TranscriptionReply;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_provider::studio_dispatch::media;
use indexmap::IndexMap;
use secrecy::SecretString;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
const OPENAI_MAX_RETRIES: u32 = 2;
pub(crate) struct ProductionCalls {
    pub(crate) executor: Arc<ChatExecutor>,
}
#[async_trait]
impl AudioCalls for ProductionCalls {
    async fn speech(&self, call: SpeechCallInput<'_>) -> Result<ServedSpeech, AudioFailure> {
        let (deployment, model) = openai_deployment(&self.executor, call.model)?;
        let request = SpeechRequest {
            model,
            input: call.input,
            voice: call.voice,
            options: call.options,
        };
        let response = run_speech(request, speech_connection(deployment), &self.executor).await?;
        Ok(ServedSpeech {
            content_type: response.content_type,
            body: response.body,
            model_id: deployment.model_id.clone(),
            api_base: deployment.api_base.clone(),
        })
    }
    async fn transcription(
        &self,
        call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure> {
        let deployment = pick_deployment(&self.executor, call.model).map_err(call_failure)?;
        if let Some(model) = media::studio_model(deployment) {
            return studio_transcription(self, deployment, model, &call).await;
        }
        let request = transcription_request(openai_model(deployment)?, &call);
        let exchange = TranscriptionCall {
            input: call.upload.filename.clone(),
            file: call.upload,
            connection: transcription_connection(deployment),
            boundary: Uuid::new_v4(),
        };
        let reply = run_transcription(&self.executor, &exchange, &request).await?;
        Ok(ServedTranscription {
            response: reply.response,
            additional_headers: reply.provider_headers.additional_headers,
            model_id: deployment.model_id.clone(),
            api_base: deployment.api_base.clone(),
        })
    }
}
fn openai_deployment<'executor>(
    executor: &'executor ChatExecutor,
    model: &str,
) -> Result<(&'executor ChatDeployment, &'executor str), AudioFailure> {
    let deployment = pick_deployment(executor, model).map_err(call_failure)?;
    Ok((deployment, openai_model(deployment)?))
}
fn openai_model(deployment: &ChatDeployment) -> Result<&str, AudioFailure> {
    let Provider::OpenAi {
        model: provider_model,
    } = &deployment.provider
    else {
        return Err(unsupported(deployment));
    };
    Ok(provider_model.as_str())
}
// LiteLLM copies the exception's own message and status; GeminiError has no type or param, so both read "None".
async fn studio_transcription(
    calls: &ProductionCalls,
    deployment: &ChatDeployment,
    model: &str,
    call: &TranscriptionCallInput<'_>,
) -> Result<ServedTranscription, AudioFailure> {
    let input = media::StudioTranscriptionInput {
        model,
        audio: call.upload,
        data: call.data,
        api_key: deployment.api_key.as_ref(),
        api_base: (!deployment.api_base.is_empty()).then(|| deployment.api_base.as_str()),
        timeout: deployment.timeout,
    };
    let reply = media::transcribe(
        &calls.executor.client,
        &calls.executor.vertex_dispatch_settings,
        &input,
    )
    .await
    .map_err(studio_failure)?;
    Ok(ServedTranscription {
        response: reply.response,
        additional_headers: reply.additional_headers,
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
    })
}
fn studio_failure(error: media::StudioFailure) -> AudioFailure {
    AudioFailure::Other(generic_failure(
        error.message,
        None,
        None,
        Some(error.status),
        None,
    ))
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
fn speech_connection(deployment: &ChatDeployment) -> SpeechConnection {
    let base = connection_base(deployment);
    SpeechConnection {
        api_key: base.api_key,
        api_base: base.api_base,
        timeout: base.timeout,
        max_retries: base.max_retries,
        organization: deployment.organization.clone(),
        project: None,
        environment_organization: None,
        environment_project: None,
        client: None,
        shared_session: None,
    }
}
fn transcription_connection(deployment: &ChatDeployment) -> TranscriptionConnection {
    let base = connection_base(deployment);
    TranscriptionConnection {
        api_key: base.api_key,
        environment_api_key: None,
        api_base: base.api_base,
        timeout: base.timeout,
        max_retries: base.max_retries,
        shared_session: None,
    }
}
async fn run_speech(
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
    AudioFailure::Other(generic_failure(
        format!(
            "betterlite does not serve {} audio requests yet",
            deployment.litellm_model
        ),
        None,
        None,
        Some(400),
        None,
    ))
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
