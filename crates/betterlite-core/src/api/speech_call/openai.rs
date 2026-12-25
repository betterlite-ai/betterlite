use std::future::Future;

use betterlite_config::sections::speech_call::Settings;
use betterlite_models::resolution::ResolvedModel;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::call::{SpeechCall as NativeSpeechCall, audio_speech};
use betterlite_openai::speech::client::SpeechConnection;
use betterlite_openai::speech::request::{SpeechOptions, SpeechRequest};
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;

use crate::api::resource_sdk_settings::live_chains::{ReadAs, live_value};
use crate::api::speech_chat_bridge::SpeechCompletions;

use super::call::SpeechCall;
use super::error::SpeechCallError;
use super::logging::{SpeechCallLogging, SpeechLoggerAdapter};
use super::operations::{SpeechConfigSource, SpeechOperations};
use super::service::{BranchCall, SpeechDispatch};

// OpenAI's SDK default when none of the base tiers is set
pub(crate) const DEFAULT_OPENAI_API_BASE: &str = "https://api.openai.com/v1";

// the credential tiers the OpenAI SDK call resolves, in speech's precedence order
struct OpenAiConfig {
    base: String,
    key: SecretString,
    organization: Option<String>,
    project: Option<String>,
}

// speech's OpenAI branch reads base, key, organization and project through get_secret, all before the SDK refuses a missing key
async fn openai_config(
    call: &SpeechCall,
    resolved: &ResolvedModel,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<OpenAiConfig, SpeechCallError> {
    let base_tiers = [resolved.api_base.as_deref(), settings.api_base.as_deref()];
    let base_names = ["OPENAI_BASE_URL", "OPENAI_API_BASE"];
    let base = live_value(secrets, &base_tiers, &base_names, ReadAs::Secret).await?;
    let key_tiers = [&call.api_key, &settings.api_key, &settings.openai_key]
        .map(|tier| tier.as_ref().map(SecretString::expose_secret));
    let found_key = live_value(secrets, &key_tiers, &["OPENAI_API_KEY"], ReadAs::Secret).await?;
    let organization_tiers = [
        call.organization.as_deref(),
        settings.organization.as_deref(),
    ];
    let organization = live_value(
        secrets,
        &organization_tiers,
        &["OPENAI_ORGANIZATION"],
        ReadAs::Secret,
    )
    .await?;
    let project_tiers = [call.project.as_deref(), settings.project.as_deref()];
    let project = live_value(secrets, &project_tiers, &["OPENAI_PROJECT"], ReadAs::Secret).await?;
    let key = found_key.ok_or_else(|| SpeechCallError::Sdk {
        class: "OpenAIError",
        message: String::from(
            "The api_key client option must be set either by passing api_key to the client or by setting the OPENAI_API_KEY environment variable",
        ),
    })?;
    Ok(OpenAiConfig {
        base: base.map_or_else(
            || DEFAULT_OPENAI_API_BASE.to_owned(),
            |value| value.expose_secret().to_owned(),
        ),
        key,
        organization: organization.map(|value| value.expose_secret().to_owned()),
        project: project.map(|value| value.expose_secret().to_owned()),
    })
}

// the mapped options as the SDK call's typed options; a field outside it is a bug here, not a caller error
fn speech_options(optional_params: &Object) -> Result<SpeechOptions, SpeechCallError> {
    serde_json::from_value(Value::Object(optional_params.clone())).map_err(|source| {
        SpeechCallError::Internal {
            message: source.to_string(),
        }
    })
}

// the workspace denies multiple_inherent_impl, so the OpenAI branch lives on this trait
pub(crate) trait SpeechOpenAi<'service> {
    fn openai_branch<'call>(
        &'call self,
        branch: &'call BranchCall<'service, '_>,
        logging: &'call mut dyn SpeechCallLogging,
    ) -> impl Future<Output = Result<BinaryContent, SpeechCallError>> + Send + 'call;
}

impl<'service, Transport, Completions, Configs, Operations> SpeechOpenAi<'service>
    for SpeechDispatch<'service, Transport, Completions, Configs, Operations>
where
    Transport: SpeechTransport + Sync,
    Completions: SpeechCompletions<Error = SpeechCallError> + Sync,
    Configs: SpeechConfigSource + Sync,
    Operations: SpeechOperations + Sync,
{
    // B514 over the credential chains speech applies before the OpenAI SDK call
    async fn openai_branch(
        &self,
        branch: &BranchCall<'service, '_>,
        logging: &mut dyn SpeechCallLogging,
    ) -> Result<BinaryContent, SpeechCallError> {
        let Some(SpeechVoice::Name(name)) = &branch.voice else {
            return Err(SpeechCallError::BadRequest {
                message: String::from(
                    "'voice' is required to be passed as a string for OpenAI TTS",
                ),
            });
        };
        let config =
            openai_config(branch.call, branch.resolved, self.settings, self.secrets).await?;
        let options = speech_options(&branch.optional_params)?;
        let connection = SpeechConnection {
            api_key: Some(config.key),
            api_base: Some(config.base),
            timeout: self.timeout(branch.call)?,
            max_retries: branch.call.max_retries(self.settings),
            organization: config.organization,
            project: config.project,
            environment_organization: None,
            environment_project: None,
            client: branch.call.client.clone(),
            shared_session: branch.call.shared_session.clone(),
        };
        let call = NativeSpeechCall {
            request: SpeechRequest {
                model: &branch.resolved.model,
                input: &branch.call.input,
                voice: name,
                options: &options,
            },
            connection,
            aspeech: branch.call.aspeech,
        };
        let response =
            audio_speech(call, &mut SpeechLoggerAdapter { logging }, self.transport)?.await?;
        Self::content(response).await
    }
}
