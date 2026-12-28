use std::future::Future;

use betterlite_config::sections::speech_call::Settings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::ProviderIdentity;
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
    // LiteLLM proxies can use OPENAI_API_KEY as their master key.
    pub(crate) const CREDENTIAL_PROVIDERS: [ProviderIdentity; 2] = [
        ProviderIdentity::Known(ProviderId::Openai),
        ProviderIdentity::Known(ProviderId::LitellmProxy),
    ];

    // A proxy can use the OpenAI chain, but its own key belongs only to a configured destination.
    pub(crate) fn provider_key<'key>(
        bases: [Option<&str>; 2],
        resolved: Option<&'key SecretString>,
    ) -> Option<&'key SecretString> {
        if bases.into_iter().flatten().all(str::is_empty) {
            return None;
        }
        resolved
    }

    // A compatible transport must never send a provider's credentials or audio to an OpenAI fallback.
    pub(crate) async fn provider_connection<const N: usize>(
        secrets: &LiveSecrets,
        bases: [Option<&str>; 2],
        keys: [Option<&SecretString>; N],
    ) -> Result<(Option<String>, Option<SecretString>), LiveChainError> {
        let Some(base) = live_value(secrets, &bases, &[], ReadAs::Secret).await? else {
            return Ok((None, None));
        };
        let api_base = base.expose_secret().to_owned();
        let tiers = keys.map(|tier| tier.map(SecretString::expose_secret));
        let api_key = live_value(secrets, &tiers, &[], ReadAs::Secret).await?;
        Ok((Some(api_base), api_key))
    }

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
        [key, provider_key]: [Option<&SecretString>; 2],
        [organization, project]: [Option<&str>; 2],
        settings: &Settings,
        secrets: &LiveSecrets,
    ) -> Result<Self, SpeechCallError> {
        let read = ReadAs::Secret;
        let api_base = Self::base(secrets, [base, settings.api_base.as_deref()]).await?;
        let keys = [
            key,
            settings.api_key.as_ref(),
            provider_key,
            settings.openai_key.as_ref(),
        ];
        let tiers = keys.map(|tier| tier.map(SecretString::expose_secret));
        let api_key = live_value(secrets, &tiers, &["OPENAI_API_KEY"], read).await?;
        let org = [organization, settings.organization.as_deref()];
        let account = live_value(secrets, &org, &["OPENAI_ORGANIZATION"], read).await?;
        let projects = [project, settings.project.as_deref()];
        let selected = live_value(secrets, &projects, &["OPENAI_PROJECT"], read).await?;
        Ok(Self {
            api_base,
            api_key,
            organization: account.map(|value| value.expose_secret().to_owned()),
            project: selected.map(|value| value.expose_secret().to_owned()),
        })
    }

    async fn for_branch(
        branch: &BranchCall<'_, '_>,
        settings: &Settings,
        secrets: &LiveSecrets,
    ) -> Result<Self, SpeechCallError> {
        let call = branch.call;
        let base = branch.resolved.api_base.as_deref();
        let key = call.api_key.as_ref();
        let global = settings.api_base.as_deref();
        let resolved = branch.resolved.api_key.as_ref();
        if Self::CREDENTIAL_PROVIDERS.contains(&branch.resolved.provider) {
            let scopes = [call.organization.as_deref(), call.project.as_deref()];
            let keys = [key, Self::provider_key([base, global], resolved)];
            return Self::openai_config(base, keys, scopes, settings, secrets).await;
        }
        let client_base = call.client.as_ref().map(|client| client.base_url.as_str());
        let bases = [client_base.or(base), global];
        let keys = [key, settings.api_key.as_ref(), resolved];
        let (api_base, api_key) = Self::provider_connection(secrets, bases, keys).await?;
        let provider = branch.resolved.provider.slug();
        Ok(Self {
            api_base: api_base.ok_or_else(|| SpeechCallError::BadRequest {
                message: format!("api_base is required for {provider} speech"),
            })?,
            api_key,
            organization: None,
            project: None,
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
            api_key: config.api_key,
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
