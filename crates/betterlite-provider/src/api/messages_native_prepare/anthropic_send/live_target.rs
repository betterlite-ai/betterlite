use async_trait::async_trait;
use betterlite_core::api::messages_native_prepare::environment::carries_credential;
use betterlite_core::messages_host_binding::live::{AnthropicReads, anthropic_settings};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::failure::{FailureContext, MessagesFailure};
use super::send::{AnthropicTarget, MessagesTarget, PreparedTarget, TargetCall};

pub struct LiveAnthropicTarget<'host> {
    pub secrets: &'host LiveSecrets,
    pub use_bearer_for_custom_base: bool,
}

#[async_trait]
impl MessagesTarget for LiveAnthropicTarget<'_> {
    async fn prepare(
        &self,
        call: TargetCall<'_>,
        context: &FailureContext<'_>,
    ) -> Result<PreparedTarget, MessagesFailure> {
        let reads = AnthropicReads {
            key: call.api_key.is_none() && !carries_credential(&call.headers),
            base: call.api_base.is_none_or(str::is_empty),
        };
        let mut settings = anthropic_settings(self.secrets, reads)
            .await
            .map_err(|error| MessagesFailure::plain(error.to_string()))?;
        settings.use_bearer_for_custom_base = self.use_bearer_for_custom_base;
        AnthropicTarget {
            settings: &settings,
        }
        .prepare(call, context)
        .await
    }
}
