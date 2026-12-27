mod elevenlabs;
mod polly;
mod transport;

use std::collections::BTreeMap;

use betterlite_config::sections::speech_call::Settings;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::live_reads::{AudioProvider, CallValues, provider_answers};
use crate::api::polly::speech::credentials::CredentialResolver;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{SpeechOperation, SpeechOperations};

pub struct ProviderSpeechOperations<'deps, T> {
    pub transport: &'deps T,
    pub settings: &'deps Settings,
    pub secrets: &'deps LiveSecrets,
    pub credentials: Option<&'deps dyn CredentialResolver>,
}

impl<T> SpeechOperations for ProviderSpeechOperations<'_, T>
where
    T: SpeechTransport + Sync,
{
    async fn execute(
        &self,
        operation: SpeechOperation<'_>,
    ) -> Result<BinaryContent, SpeechCallError> {
        let request = match operation.provider.as_str() {
            "elevenlabs" => {
                let key = elevenlabs::explicit_key(&operation);
                let call = CallValues {
                    api_key: key.as_ref(),
                    api_base: operation.api_base.as_deref(),
                    settings_keys: [
                        self.settings.api_key.as_ref(),
                        self.settings.openai_key.as_ref(),
                    ],
                    explicit_region: false,
                };
                let answers =
                    speech_answers(AudioProvider::ElevenLabsSpeech, &call, self.secrets).await?;
                elevenlabs::request(&operation, &call, &answers)?
            }
            "aws_polly" => {
                let call = polly::call_values(&operation)?;
                let answers = speech_answers(AudioProvider::AwsPolly, &call, self.secrets).await?;
                polly::request(&operation, &answers, self.credentials).await?
            }
            other => {
                return Err(SpeechCallError::Internal {
                    message: format!("the speech operations do not serve the provider {other}"),
                });
            }
        };
        let reply = self
            .transport
            .send(request)
            .await
            .map_err(|source| SpeechCallError::Sdk {
                class: "APIConnectionError",
                message: source.to_string(),
            })?;
        transport::content(reply).await
    }
}

async fn speech_answers(
    provider: AudioProvider,
    call: &CallValues<'_>,
    secrets: &LiveSecrets,
) -> Result<BTreeMap<String, String>, SpeechCallError> {
    provider_answers(provider, call, secrets)
        .await
        .map_err(|error| SpeechCallError::Internal {
            message: provider.lookup_failure(call, &error),
        })
}
