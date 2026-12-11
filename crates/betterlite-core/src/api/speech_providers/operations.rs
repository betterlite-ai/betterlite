mod elevenlabs;
mod polly;
mod transport;

use std::collections::BTreeMap;

use betterlite_config::sections::speech_call::Settings;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::speech::result::SpeechTransport;

use super::settings::SpeechProviderSettings;
use crate::api::polly::speech::credentials::CredentialResolver;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{SpeechOperation, SpeechOperations};

pub struct ProviderSpeechOperations<'deps, T> {
    pub transport: &'deps T,
    pub settings: &'deps Settings,
    pub providers: &'deps SpeechProviderSettings,
    pub environment: &'deps BTreeMap<String, String>,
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
            "elevenlabs" => elevenlabs::request(&operation, self.settings, self.providers)?,
            "aws_polly" => polly::request(&operation, self.environment, self.credentials).await?,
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
