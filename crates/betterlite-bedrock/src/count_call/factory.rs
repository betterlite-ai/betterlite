use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use crate::credentials::CredentialSource;

use super::counter::BedrockTokenCounter;
use super::handler::{BedrockCountTokensHandler, CountTokensTransport};

#[derive(Clone)]
pub struct BedrockModelInfo {
    // boto3's profile region, which no get_secret call reads
    pub session_region: Option<String>,
    pub secrets: LiveSecrets,
}

impl BedrockModelInfo {
    // LiteLLM's factory builds a counter from no state, so no credential lookup, gate or IO runs here
    #[must_use]
    pub fn get_token_counter<T, C>(
        &self,
        transport: T,
        credentials: C,
    ) -> BedrockTokenCounter<BedrockCountTokensHandler<T, C>>
    where
        T: CountTokensTransport,
        C: CredentialSource,
    {
        BedrockTokenCounter {
            handler: BedrockCountTokensHandler {
                transport,
                credentials,
                session_region: self.session_region.clone(),
                secrets: self.secrets.clone(),
            },
        }
    }
}
