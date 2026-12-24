mod elevenlabs;
mod minimax;
mod polly;
mod runway;
mod transport;

use std::collections::BTreeMap;

use betterlite_config::sections::speech_call::Settings;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use crate::api::polly::speech::credentials::CredentialResolver;
use crate::api::runway::tasks::poll::TaskTransport;
use crate::api::runway::video_lifecycle::artifact::ArtifactTransport;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{SpeechOperation, SpeechOperations};

pub struct ProviderSpeechOperations<'deps, T> {
    pub transport: &'deps T,
    pub settings: &'deps Settings,
    pub secrets: &'deps LiveSecrets,
    // the environment at startup, for the names LiteLLM reads once at import
    pub environment: &'deps BTreeMap<String, String>,
    pub credentials: Option<&'deps dyn CredentialResolver>,
}

impl<T> SpeechOperations for ProviderSpeechOperations<'_, T>
where
    T: SpeechTransport + TaskTransport + ArtifactTransport + Sync,
{
    async fn execute(
        &self,
        operation: SpeechOperation<'_>,
    ) -> Result<BinaryContent, SpeechCallError> {
        let request = match operation.provider.as_str() {
            "elevenlabs" => {
                let answers = elevenlabs::answers(&operation, self.settings, self.secrets).await?;
                elevenlabs::request(&operation, self.settings, &answers)?
            }
            "aws_polly" => polly::request(&operation, self.secrets, self.credentials).await?,
            "minimax" => {
                return minimax::speech(&operation, self.transport, self.settings, self.secrets)
                    .await;
            }
            "runwayml" => return runway::speech(&operation, self).await,
            other => {
                return Err(SpeechCallError::Internal {
                    message: format!("the speech operations do not serve the provider {other}"),
                });
            }
        };
        let reply = transport::send(self.transport, request).await?;
        Ok(BinaryContent::from_response(
            transport::buffered(reply).await?,
        ))
    }
}
