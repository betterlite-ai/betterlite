use std::future::Future;

use betterlite_config::sections::speech_call::Settings;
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

use crate::api::resource_sdk_settings::live_chains::{LiveChainError, ReadAs, live_value};
use crate::api::speech_chat_bridge::SpeechCompletions;

use super::error::SpeechCallError;
use super::logging::{SpeechCallLogging, SpeechLoggerAdapter};
use super::operations::{SpeechConfigSource, SpeechOperations};
use super::service::{BranchCall, OpenAiSpeech, SpeechDispatch};

// OpenAI's SDK default when none of the base tiers is set
pub(crate) const DEFAULT_OPENAI_API_BASE: &str = "https://api.openai.com/v1";

impl OpenAiSpeech {
    // Sharing the audio transport does not authorize a provider to receive OpenAI credentials.
    pub(crate) const CREDENTIAL_PROVIDERS: [&'static str; 2] = ["openai", "litellm_proxy"];

    // Speech and transcription share this chain but read the key and organization in opposite order.
    pub(crate) async fn base(
        secrets: &LiveSecrets,
        tiers: [Option<&str>; 2],
    ) -> Result<String, LiveChainError> {
        let names = ["OPENAI_BASE_URL", "OPENAI_API_BASE"];
        let base = live_value(secrets, &tiers, &names, ReadAs::Secret).await?;
        Ok(base
            .as_ref()
            .map_or(DEFAULT_OPENAI_API_BASE, SecretString::expose_secret)
            .to_owned())
    }

    pub async fn openai_config(
        base: Option<&str>,
        key: Option<&SecretString>,
        [organization, project]: [Option<&str>; 2],
        settings: &Settings,
        secrets: &LiveSecrets,
    ) -> Result<Self, SpeechCallError> {
        let read = ReadAs::Secret;
        let api_base = Self::base(secrets, [base, settings.api_base.as_deref()]).await?;
        let keys = [key, settings.api_key.as_ref(), settings.openai_key.as_ref()];
        let tiers = keys.map(|tier| tier.map(SecretString::expose_secret));
        let credential = live_value(secrets, &tiers, &["OPENAI_API_KEY"], read).await?;
        let org = [organization, settings.organization.as_deref()];
        let account = live_value(secrets, &org, &["OPENAI_ORGANIZATION"], read).await?;
        let projects = [project, settings.project.as_deref()];
        let selected = live_value(secrets, &projects, &["OPENAI_PROJECT"], read).await?;
        Self::from_credentials(api_base, credential, account, selected)
    }

    async fn for_branch(
        branch: &BranchCall<'_, '_>,
        settings: &Settings,
        secrets: &LiveSecrets,
    ) -> Result<Self, SpeechCallError> {
        let call = branch.call;
        let base = branch.resolved.api_base.as_deref();
        let key = call.api_key.as_ref();
        if Self::CREDENTIAL_PROVIDERS.contains(&branch.resolved.provider.slug()) {
            let scopes = [call.organization.as_deref(), call.project.as_deref()];
            return Self::openai_config(base, key, scopes, settings, secrets).await;
        }
        let api_base = Self::base(secrets, [base, settings.api_base.as_deref()]).await?;
        let keys = [key, settings.api_key.as_ref()];
        let tiers = keys.map(|tier| tier.map(SecretString::expose_secret));
        let credential = live_value(secrets, &tiers, &[], ReadAs::Secret).await?;
        Self::from_credentials(api_base, credential, None, None)
    }

    fn from_credentials(
        api_base: String,
        credential: Option<SecretString>,
        organization: Option<SecretString>,
        project: Option<SecretString>,
    ) -> Result<Self, SpeechCallError> {
        // The SDK validates the key only after both scope lookups.
        let Some(api_key) = credential else {
            return Err(SpeechCallError::Sdk {
                class: "OpenAIError",
                message: String::from(
                    "The api_key client option must be set either by passing api_key to the client or by setting the OPENAI_API_KEY environment variable",
                ),
            });
        };
        Ok(Self {
            api_base,
            api_key,
            organization: organization.map(|value| value.expose_secret().to_owned()),
            project: project.map(|value| value.expose_secret().to_owned()),
        })
    }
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
                message: "'voice' is required to be passed as a string for OpenAI TTS".to_owned(),
            });
        };
        let call = branch.call;
        let config = OpenAiSpeech::for_branch(branch, self.settings, self.secrets).await?;
        let options = speech_options(&branch.optional_params)?;
        let connection = SpeechConnection {
            api_key: Some(config.api_key),
            api_base: Some(config.api_base),
            timeout: self.timeout(call)?,
            max_retries: call.max_retries(self.settings),
            organization: config.organization,
            project: config.project,
            environment_organization: None,
            environment_project: None,
            client: call.client.clone(),
            shared_session: call.shared_session.clone(),
        };
        let native = NativeSpeechCall {
            request: SpeechRequest {
                model: &branch.resolved.model,
                input: &call.input,
                voice: name,
                options: &options,
            },
            connection,
            aspeech: call.aspeech,
        };
        let response =
            audio_speech(native, &mut SpeechLoggerAdapter { logging }, self.transport)?.await?;
        Self::content(response).await
    }
}
