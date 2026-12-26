use async_trait::async_trait;
use betterlite_core::api::messages_native_prepare::environment::carries_credential;
use betterlite_core::messages_host_binding::live::{AnthropicReach, anthropic_settings};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::failure::{FailureContext, MessagesFailure};
use super::send::{AnthropicTarget, MessagesTarget, PreparedTarget, TargetCall};

// Anthropic's own config over settings read per call, so a manager-held or rotated key reaches the next request.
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
        // get_auth_header runs only when the call names no key and forwards no credential header, get_api_base only past an unset base
        let reach = AnthropicReach {
            key: call.api_key.is_none() && !carries_credential(&call.headers),
            base: call.api_base.is_none_or(str::is_empty),
        };
        let settings = anthropic_settings(self.secrets, reach, self.use_bearer_for_custom_base)
            .await
            .map_err(|error| MessagesFailure::plain(error.to_string()))?;
        AnthropicTarget {
            settings: &settings,
        }
        .prepare(call, context)
        .await
    }
}
