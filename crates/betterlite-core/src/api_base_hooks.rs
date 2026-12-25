mod tests;

use betterlite_config::sections::copilot_chat::Settings as CopilotSettings;
use betterlite_models::api_base_lookup::{ApiBaseError, ApiBaseHooks, LoginFreeProvider};
use betterlite_openai::chatgpt::chat::Authenticator;
use betterlite_openai::copilot::headers::DEFAULT_COPILOT_API_BASE;

use crate::api::vertex_location::validate_vertex_location;

// the Claude partner url B1304's create_vertex_url builds, once the location passed B1305
pub struct VertexClaudeTarget<'target> {
    pub location: &'target str,
    pub project: &'target str,
    pub model: &'target str,
    pub stream: bool,
}

// betterlite-vertex depends on this crate, so its create_vertex_url comes in from the caller
pub type VertexClaudeUrl = fn(&VertexClaudeTarget<'_>) -> Result<String, ApiBaseError>;

// get_api_base's login-free bases and Vertex Claude url, all answered without a network call or an await
pub struct ProviderApiBaseHooks<Login> {
    // the endpoint B1513's key file cached, read by the caller since this sync hook cannot await the file
    pub copilot_endpoint: Option<String>,
    pub copilot: CopilotSettings,
    pub chatgpt: Login,
    pub vertex_url: VertexClaudeUrl,
}

impl<Login: Authenticator> ApiBaseHooks for ProviderApiBaseHooks<Login> {
    // api_base_without_login's `or` chain: an empty cached endpoint falls through to the variable, then the public API
    fn login_free_api_base(&self, provider: LoginFreeProvider) -> Option<String> {
        match provider {
            LoginFreeProvider::GithubCopilot => {
                let cached = self
                    .copilot_endpoint
                    .as_ref()
                    .filter(|endpoint| !endpoint.is_empty());
                let chosen = match (cached, self.copilot.api_base.as_ref()) {
                    (Some(base), _) | (None, Some(base)) => base.as_str(),
                    (None, None) => DEFAULT_COPILOT_API_BASE,
                };
                Some(chosen.to_owned())
            }
            LoginFreeProvider::Chatgpt => Some(self.chatgpt.api_base().to_owned()),
        }
    }

    fn vertex_claude_url(
        &self,
        location: &str,
        project: &str,
        model: &str,
        stream: bool,
    ) -> Result<String, ApiBaseError> {
        let checked = validate_vertex_location(Some(location)).map_err(|error| {
            ApiBaseError::InvalidVertexLocation {
                message: error.to_string(),
            }
        })?;
        (self.vertex_url)(&VertexClaudeTarget {
            location: checked,
            project,
            model,
            stream,
        })
    }
}
