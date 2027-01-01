use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
use betterlite_core::api::transcription_call::target::{InjectedTranscription, TranscriptionInput};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::watsonx_audio::request::SUPPORTED_OPENAI_PARAMS;
use betterlite_openai::watsonx_auth::WatsonxAuth;
use betterlite_openai::watsonx_auth::environment::WatsonxEnvironment;
use betterlite_openai::watsonx_auth::live_reads::{
    AuthNames, CredentialReads, auth_names, credential_names,
};
use betterlite_openai::watsonx_auth::types::WatsonxParams;
use betterlite_provider::api::transcription_contract::AudioFile as ProviderAudioFile;
use betterlite_provider::watsonx_transcription::error::WatsonxTranscriptionError;
use betterlite_provider::watsonx_transcription::{WatsonxTranscription, WatsonxTranscriptionCall};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;

use super::ServerTranscription;
use super::error::DispatchFailure;
use super::http;
use crate::api::audio_routes::production::support::pre_post_env;

pub(super) struct WatsonxMapper;

pub(super) static WATSONX_MAPPER: WatsonxMapper = WatsonxMapper;

impl OptionalParamsMapper for WatsonxMapper {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_OPENAI_PARAMS.map(str::to_owned).to_vec()
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        mut optional_params: Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, MapperError> {
        for name in SUPPORTED_OPENAI_PARAMS {
            if let Some(value) = non_default_params.get(name) {
                optional_params.insert(String::from(name), value.clone());
            }
        }
        Ok(optional_params)
    }
}

pub(super) async fn watsonx(
    server: &ServerTranscription<'_>,
    operation: InjectedTranscription<'_>,
) -> Result<TranscriptionAnswer, DispatchFailure> {
    let input = &operation.input;
    let (optional, litellm) = http::params(input)?;
    let auth = watsonx_auth(server, input, &optional).await?;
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
    let mut lent = server.lent()?;
    let env = pre_post_env(server.state);
    let mut log = LogContext {
        state: &mut lent,
        env: &env,
    };
    let mut transcription = WatsonxTranscription {
        auth: &auth,
        client: &server.state.shared.client,
        log: &mut log,
    };
    let transcribed = transcription.transcribe(&call).await;
    *server
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = lent;
    let reply = transcribed.map_err(watsonx_failure)?;
    Ok(http::reply_answer(reply))
}

// validate_environment's names and then _get_base_url's are read at the call; a transcription reads no project, region or space name
async fn watsonx_auth(
    server: &ServerTranscription<'_>,
    input: &TranscriptionInput<'_>,
    optional: &Object,
) -> Result<WatsonxAuth<ProxiedClient>, DispatchFailure> {
    let params: WatsonxParams = optional.clone().into_iter().collect();
    let secrets = &server.state.shared.live_secrets;
    let mut answers = BTreeMap::new();
    let call = AuthNames {
        authorized: false,
        params: &params,
        api_key: input.api_key,
    };
    auth_names(call, secrets, &mut answers)
        .await
        .map_err(|source| lookup_failure(&source))?;
    credential_names(
        CredentialReads::base_only(input.api_base),
        secrets,
        &mut answers,
    )
    .await
    .map_err(|source| lookup_failure(&source))?;
    let environment = WatsonxEnvironment::from_lookup(&answers);
    WatsonxAuth::new(
        environment,
        server.state.shared.client.clone(),
        Arc::new(epoch_seconds),
    )
    .map_err(|error| DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    })
}

// the lookup error names the variable and never its value
fn lookup_failure(error: &SecretLookupError) -> DispatchFailure {
    DispatchFailure::Provider {
        status: None,
        message: error.to_string(),
    }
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

// the wall clock only seeds the Watsonx token cache, whose TTL no test in this module can read
#[cfg_attr(test, mutants::skip)]
fn epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}
