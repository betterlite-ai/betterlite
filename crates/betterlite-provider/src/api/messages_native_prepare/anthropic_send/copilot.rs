use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::copilot_messages::error::CopilotMessagesError;
use betterlite_core::api::copilot_messages::{MessagesConfig, MessagesRequest};
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_openai::copilot::device_auth::error::DeviceAuthError;

use super::failure::{FailureContext, MessagesFailure};
use super::send::{MessagesTarget, PreparedTarget, TargetCall};

mod tests;

// LiteLLM's GithubCopilotAnthropicMessagesConfig: the Copilot session headers and the trusted Copilot host.
pub struct CopilotTarget {
    pub runtime: Arc<SubscriptionRuntime>,
}

impl CopilotTarget {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the port and every test build a target per call
    pub const fn new(runtime: Arc<SubscriptionRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl MessagesTarget for CopilotTarget {
    async fn prepare(
        &self,
        call: TargetCall<'_>,
        _context: &FailureContext<'_>,
    ) -> Result<PreparedTarget, MessagesFailure> {
        let credentials = self
            .runtime
            .copilot_authenticator()
            .map_err(|error| login_failure(&error))?;
        let mut config = MessagesConfig { credentials };
        let request = MessagesRequest {
            optional_params: call.optional_params,
            messages: call.messages,
        };
        let environment = config
            .validate_environment(call.headers, &request, call.model)
            .await
            .map_err(|error| authentication_failure(&error))?;
        let url = config.get_complete_url(Some(&environment.api_base)).await;
        Ok(PreparedTarget {
            headers: environment.headers,
            url,
        })
    }
}

// LiteLLM's Authenticator constructor opens the token directory, and a proxy answers its raw failure as a 500.
fn login_failure(error: &DeviceAuthError) -> MessagesFailure {
    let status = error.status().unwrap_or(500_u16);
    let message = format!("the GitHub Copilot token directory cannot be opened: {error}");
    MessagesFailure::with_status(status, "InternalServerError", message)
}

// validate_environment raises LiteLLM's AuthenticationError for every GetAPIKeyError; only a beta refusal is plain.
fn authentication_failure(error: &CopilotMessagesError) -> MessagesFailure {
    match error {
        CopilotMessagesError::Authentication { .. } => {
            MessagesFailure::with_status(401_u16, "AuthenticationError", error.to_string())
        }
        CopilotMessagesError::Beta(_) => MessagesFailure::plain(error.to_string()),
    }
}
