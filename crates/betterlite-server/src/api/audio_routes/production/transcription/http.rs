use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_core::api::transcription_call::target::{
    InjectedTranscription, OpenAiTranscription, TranscriptionInput,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::transcription_contract::AudioFile as ProviderAudioFile;
use betterlite_provider::api::transcription_http::config::{
    Headers as HttpHeaders, TranscriptionHttpConfig,
};
use betterlite_provider::api::transcription_http::error::TranscriptionHttpError;
use betterlite_provider::api::transcription_http::reply::TranscriptionReply as HttpReply;
use betterlite_provider::api::transcription_http::{
    TranscriptionCall as HttpCall, TranscriptionDeps, audio_transcriptions,
};
use betterlite_provider::dispatch::deepgram::DeepgramTranscription;
use betterlite_provider::dispatch::elevenlabs::ElevenLabsTranscription;
use betterlite_provider::dispatch::hosted_vllm::HostedVllmTranscription;
use secrecy::ExposeSecret;

use super::super::support::pre_post_env;
use super::ServerTranscription;
use super::error::{DispatchFailure, dispatch_encode};

pub(super) async fn openai(
    server: &ServerTranscription<'_>,
    operation: OpenAiTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    if !server.model.starts_with("hosted_vllm/") {
        return Err(DispatchFailure::Unsupported);
    }
    let config = HostedVllmTranscription {
        api_key: server.providers.hosted_vllm_api_key.clone(),
    };
    post(server, &config, &operation.input, "hosted_vllm").await
}

pub(super) async fn native(
    server: &ServerTranscription<'_>,
    operation: InjectedTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    match operation.config {
        Some(AudioTranscriptionConfigTag::ElevenLabs) => {
            let config = ElevenLabsTranscription {
                api_key: server.providers.elevenlabs_api_key.clone(),
                api_base: server.providers.elevenlabs_api_base.clone(),
            };
            post(server, &config, &operation.input, "elevenlabs").await
        }
        Some(AudioTranscriptionConfigTag::Deepgram) => {
            let config = DeepgramTranscription {
                settings: server.providers.deepgram.clone(),
            };
            post(server, &config, &operation.input, "deepgram").await
        }
        Some(
            AudioTranscriptionConfigTag::AzureSpeech
            | AudioTranscriptionConfigTag::XAI
            | AudioTranscriptionConfigTag::OpenAIGPT
            | AudioTranscriptionConfigTag::OpenAIWhisper
            | AudioTranscriptionConfigTag::HostedVLLM
            | AudioTranscriptionConfigTag::IBMWatsonX
            | AudioTranscriptionConfigTag::OVHCloud
            | AudioTranscriptionConfigTag::Scaleway
            | AudioTranscriptionConfigTag::Mistral
            | AudioTranscriptionConfigTag::NvidiaRiva
            | AudioTranscriptionConfigTag::Soniox
            | AudioTranscriptionConfigTag::VertexGemini
            | AudioTranscriptionConfigTag::VertexAI
            | AudioTranscriptionConfigTag::Gemini
            | AudioTranscriptionConfigTag::EdenAI,
        )
        | None => Err(DispatchFailure::Unsupported),
    }
}

async fn post<C>(
    server: &ServerTranscription<'_>,
    config: &C,
    input: &TranscriptionInput<'_>,
    provider: &str,
) -> Result<TranscriptionAnswer, DispatchFailure>
where
    C: TranscriptionHttpConfig,
{
    let (optional, litellm) = params(input)?;
    let headers = HttpHeaders::new();
    let audio = ProviderAudioFile {
        filename: &input.file.filename,
        content: &input.file.file_content,
        content_type: &input.file.content_type,
    };
    let call = HttpCall {
        model: input.model,
        audio_file: audio,
        optional_params: &optional,
        litellm_params: &litellm,
        api_key: input.api_key.map(ExposeSecret::expose_secret),
        api_base: input.api_base,
        custom_llm_provider: provider,
        headers: Some(&headers),
        atranscription: Json::Bool(input.atranscription),
        timeout: Some(input.timeout),
        max_retries: input.max_retries,
        shared_session: input.shared_session,
    };
    let deps = TranscriptionDeps {
        config: Some(config),
        source: server,
        supplied: None,
    };
    let mut logging = super::logging(server, input.model)?;
    let env = pre_post_env(server.state);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    audio_transcriptions(&deps, &call, &mut log)
        .await
        .map_err(|source| http_failure(&source))
        .map(reply_answer)
}

fn params(input: &TranscriptionInput<'_>) -> Result<(Object, Object), DispatchFailure> {
    let encoded_optional =
        serde_json::to_value(&input.optional_params).map_err(|source| dispatch_encode(&source))?;
    let optional: Object =
        serde_json::from_value(encoded_optional).map_err(|source| dispatch_encode(&source))?;
    let encoded_litellm =
        serde_json::to_value(&input.litellm_params).map_err(|source| dispatch_encode(&source))?;
    let litellm: Object =
        serde_json::from_value(encoded_litellm).map_err(|source| dispatch_encode(&source))?;
    Ok((optional, litellm))
}

fn http_failure(error: &TranscriptionHttpError) -> DispatchFailure {
    let status = if let TranscriptionHttpError::Provider(source) = error {
        Some(source.status_code)
    } else {
        None
    };
    DispatchFailure::Provider {
        status,
        message: error.to_string(),
    }
}

fn reply_answer(reply: HttpReply) -> TranscriptionAnswer {
    let projected = TranscriptionProviderReply {
        response: reply.response,
        provider_headers: reply.provider_headers,
    };
    TranscriptionAnswer::Reply(Box::new(projected))
}
