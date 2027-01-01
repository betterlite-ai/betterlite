mod error;
mod http;
mod riva;
mod soniox;
mod watsonx;

#[path = "transcription/speech_providers/tests.rs"]
mod speech_providers;

use std::collections::BTreeMap;
use tokio::sync::OnceCell;

use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_core::api::speech_providers::live_reads::{
    AudioProvider, CallValues, provider_answers,
};
use betterlite_core::api::speech_providers::mappers::SpeechProviderMappers;
use betterlite_core::api::transcription_call::call::TranscriptionCall;
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionDispatch,
};
use betterlite_core::api::transcription_call::error::TranscriptionError;
use betterlite_core::api::transcription_call::service::{DurationDecoder, Transcriptions};
use betterlite_core::api::transcription_call::target::{
    InjectedTranscription, TranscriptionInput, TranscriptionTarget,
};
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::call_helpers::drop_params::normalize_drop_params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::{AudioFile as InputAudio, AudioTuple, TupleContent};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::api::transcription_http::config::{ClientRequest, ClientSource};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use secrecy::SecretString;
use uuid::Uuid;

use self::error::DispatchFailure;
use super::super::calls::{
    AudioFailure, ServedTranscription, TranscriptionCallInput, generic_failure, text_field,
};
use super::super::speech::optional_field;
use super::super::upload::NoFiles;
use super::openai::run_transcription;
use super::support::{Routing, call_logging};
use crate::state::ServerState;

pub(super) async fn transcription(
    state: &ServerState,
    call: TranscriptionCallInput<'_>,
    deployment: &ChatDeployment,
    api_key: Option<&SecretString>,
    headers: &OnceCell<ResponseHeaders>,
) -> Result<ServedTranscription, AudioFailure> {
    let routing = Routing::new(state);
    let snapshot = state.shared.model_cost.load();
    let mappers = SpeechProviderMappers::default();
    let dispatch = ServerTranscription {
        state,
        headers,
        mappers: &mappers,
        model: &deployment.litellm_model,
    };
    let (mut request, audio) = request(&call, deployment, api_key)?;
    let drop_params =
        normalize_drop_params(call.data.get("drop_params")).or(deployment.drop_policy.drop_params);
    if let Some(flag) = drop_params {
        request
            .params
            .insert(String::from("drop_params"), JsonValue::Bool(flag));
    }
    let service = Transcriptions {
        dispatch: &dispatch,
        settings: &state.config.sections.transcription_call,
        secrets: &state.shared.live_secrets,
        resolution: routing.context(&snapshot.catalog),
        bundled: snapshot.catalog.as_ref(),
        files: &NoFiles,
        decoder: DurationDecoder::Unavailable,
        redactor: &state.executor.redactor,
        logging: None,
        identify: Uuid::new_v4,
    };
    let answer = service
        .transcription(&request, audio)
        .await
        .map_err(|source| error::dispatch_failure(&source, headers))?;
    served(answer, deployment)
}

fn invalid_temperature() -> AudioFailure {
    AudioFailure::Other(generic_failure(
        String::from("temperature must be an integer"),
        Some(String::from("invalid_request_error")),
        Some(String::from("temperature")),
        Some(400),
        None,
    ))
}

pub(super) fn served(
    answer: TranscriptionAnswer,
    deployment: &ChatDeployment,
) -> Result<ServedTranscription, AudioFailure> {
    let TranscriptionAnswer::Reply(reply) = answer else {
        return Err(AudioFailure::Other(generic_failure(
            String::from("the transcription provider returned no typed reply"),
            None,
            None,
            Some(500),
            None,
        )));
    };
    Ok(ServedTranscription {
        response: reply.response,
        additional_headers: reply.provider_headers.additional_headers,
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
        cache_key: None,
    })
}

fn request<'upload>(
    call: &TranscriptionCallInput<'upload>,
    deployment: &ChatDeployment,
    api_key: Option<&SecretString>,
) -> Result<(TranscriptionCall, InputAudio<'upload>), AudioFailure> {
    let encoded = serde_json::to_value(call.data).map_err(|source| encode_failure(&source))?;
    let mut fields: Params =
        serde_json::from_value(encoded).map_err(|source| encode_failure(&source))?;
    fields.remove("model");
    fields.remove("user");
    fields.remove("api_key");
    fields.remove("extra_headers");
    let params = TranscriptionCall {
        model: deployment.litellm_model.clone(),
        language: text_field(call.data, "language").map(str::to_owned),
        prompt: text_field(call.data, "prompt").map(str::to_owned),
        response_format: text_field(call.data, "response_format").map(str::to_owned),
        timestamp_granularities: granularities(call.data),
        temperature: match text_field(call.data, "temperature") {
            Some(value) => Some(value.parse().map_err(|_error| invalid_temperature())?),
            None => temperature(call.data),
        },
        user: text_field(call.data, "user").map(str::to_owned),
        timeout: Some(deployment.timeout_seconds),
        api_key: api_key.cloned().or_else(|| deployment.api_key.clone()),
        api_base: Some(deployment.api_base.clone()).filter(|base| !base.is_empty()),
        api_version: None,
        max_retries: None,
        custom_llm_provider: None,
        base_url: None,
        atranscription: Some(Json::Bool(true)),
        client: None,
        extra_headers: optional_field(call.data, "extra_headers")?,
        shared_session: None,
        azure_ad_token: None,
        params: fields,
    };
    let audio = InputAudio::Tuple(AudioTuple {
        filename: &call.upload.filename,
        content: Some(TupleContent::Bytes(&call.upload.file_content)),
    });
    Ok((params, audio))
}

struct ServerTranscription<'deps> {
    state: &'deps ServerState,
    headers: &'deps OnceCell<ResponseHeaders>,
    mappers: &'deps SpeechProviderMappers,
    model: &'deps str,
}

impl ServerTranscription<'_> {
    async fn answers(
        &self,
        provider: AudioProvider,
        input: &TranscriptionInput<'_>,
    ) -> Result<BTreeMap<String, String>, DispatchFailure> {
        let call = CallValues {
            api_key: input.api_key,
            api_base: input.api_base,
            settings_keys: [None, None],
            explicit_region: false,
        };
        provider_answers(provider, &call, &self.state.shared.live_secrets)
            .await
            .map_err(|error| DispatchFailure::Provider {
                status: None,
                message: provider.lookup_failure(&call, &error),
            })
    }
}

impl TranscriptionDispatch for ServerTranscription<'_> {
    type Error = DispatchFailure;

    fn mapper(
        &self,
        provider: &str,
        config: Option<AudioTranscriptionConfigTag>,
    ) -> Option<&dyn OptionalParamsMapper> {
        if config == Some(AudioTranscriptionConfigTag::IBMWatsonX) {
            return Some(&watsonx::WATSONX_MAPPER);
        }
        self.mappers.select(provider, config)
    }

    async fn transcribe(
        &self,
        target: TranscriptionTarget<'_>,
    ) -> Result<TranscriptionAnswer, Self::Error> {
        match target {
            TranscriptionTarget::OpenAi(operation) => {
                if self.model.starts_with("groq/") {
                    let (exchange, request) = http::sdk_request(operation);
                    run_transcription(&self.state.executor, &exchange, &request, self.headers)
                        .await
                        .map(http::sdk_answer)
                        .map_err(http::sdk_failure)
                } else {
                    http::openai(self, operation).await
                }
            }
            TranscriptionTarget::Native(operation) => http::native(self, operation).await,
            TranscriptionTarget::NvidiaRiva(operation) => riva::riva(self, operation).await,
            TranscriptionTarget::Soniox(operation) => soniox::soniox(self, operation).await,
            TranscriptionTarget::Watsonx(operation) => watsonx::watsonx(self, operation).await,
            TranscriptionTarget::Azure(_) | TranscriptionTarget::Bedrock(_) => {
                Err(DispatchFailure::Unsupported)
            }
        }
    }

    async fn watsonx(
        &self,
        operation: InjectedTranscription<'_>,
    ) -> Result<TranscriptionAnswer, TranscriptionError<Self::Error>> {
        watsonx::watsonx(self, operation)
            .await
            .map_err(TranscriptionError::Dispatch)
    }
}

impl ClientSource for ServerTranscription<'_> {
    type Client = ProxiedClient;
    fn client(&self, _request: ClientRequest<'_>) -> Result<ProxiedClient, ClientError> {
        Ok(self.state.shared.client.clone())
    }
}

fn logging(server: &ServerTranscription<'_>, model: &str) -> Result<LoggingState, DispatchFailure> {
    call_logging(server.state, "atranscription", model).map_err(|error| DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    })
}

fn encode_failure(error: &serde_json::Error) -> AudioFailure {
    AudioFailure::Other(generic_failure(
        error.to_string(),
        None,
        None,
        Some(500),
        None,
    ))
}

fn granularities(data: &JsonObject) -> Option<Vec<String>> {
    let Some(Json::List(items)) = data.get("timestamp_granularities") else {
        return None;
    };
    items
        .iter()
        .map(|item| match item {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}

fn temperature(data: &JsonObject) -> Option<i64> {
    match data.get("temperature") {
        Some(Json::Number(number)) => number.as_i64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
