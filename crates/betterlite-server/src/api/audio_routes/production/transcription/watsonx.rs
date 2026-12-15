use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
use betterlite_core::api::transcription_call::target::InjectedTranscription;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::watsonx_auth::WatsonxAuth;
use betterlite_openai::watsonx_auth::environment::WatsonxEnvironment;
use betterlite_provider::api::transcription_contract::AudioFile as ProviderAudioFile;
use betterlite_provider::watsonx_transcription::error::WatsonxTranscriptionError;
use betterlite_provider::watsonx_transcription::{WatsonxTranscription, WatsonxTranscriptionCall};

use super::ServerTranscription;
use super::error::DispatchFailure;
use super::http;
use crate::api::audio_routes::production::support::pre_post_env;

pub(super) async fn watsonx(
    server: &ServerTranscription<'_>,
    operation: InjectedTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    let input = &operation.input;
    let (optional, litellm) = http::params(input)?;
    let environment = WatsonxEnvironment::from_lookup(server.environment);
    let auth = WatsonxAuth::new(
        environment,
        server.state.shared.client.clone(),
        Arc::new(epoch_seconds),
    )
    .map_err(|error| DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    })?;
    let audio = ProviderAudioFile {
        filename: &input.file.filename,
        content: &input.file.file_content,
        content_type: &input.file.content_type,
    };
    let call = WatsonxTranscriptionCall {
        model: input.model,
        audio_file: audio,
        api_key: input.api_key,
        api_base: input.api_base,
        optional_params: &optional,
        litellm_params: &litellm,
        timeout: Some(input.timeout),
        asynchronous: input.atranscription,
        supplied: None,
        shared_session: input.shared_session,
    };
    let mut logging = super::logging(server, input.model)?;
    let env = pre_post_env(server.state);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let mut transcription = WatsonxTranscription {
        auth: &auth,
        client: &server.state.shared.client,
        log: &mut log,
    };
    let reply = transcription
        .transcribe(&call)
        .await
        .map_err(watsonx_failure)?;
    Ok(http::reply_answer(reply))
}

fn watsonx_failure(error: WatsonxTranscriptionError) -> DispatchFailure {
    match error {
        WatsonxTranscriptionError::Http(source) => http::http_failure(source),
        WatsonxTranscriptionError::Audio(source) => {
            let status = source.status();
            DispatchFailure::Provider {
                status,
                message: source.to_string(),
            }
        }
        header @ WatsonxTranscriptionError::Header { .. } => DispatchFailure::Provider {
            status: None,
            message: header.to_string(),
        },
    }
}

fn epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}
