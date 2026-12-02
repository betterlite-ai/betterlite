use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::saml_provider::error::SamlProviderError;
use betterlite_auth::saml_provider::provider::{LoginRedirect, ProviderUrls, SamlProvider};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sso_login_entry::LoginEntrySettings;
use betterlite_http::proxy::ProxiedClient;

use crate::admin_setup::ProxyAvailability;
use crate::sso_pkce::{OsEntropy, VerifierEntropy};
use betterlite_server_base::custom_url::CustomUrls;

use super::verifier::VerifierStores;

// google_login reads every gate, provider and shared rendering setting through this one snapshot
#[derive(Clone)]
pub struct SsoLoginEntryState {
    pub settings: Arc<LoginEntrySettings>,
    pub availability: ProxyAvailability,
    pub saml: Arc<dyn SamlLogin>,
    pub custom_urls: CustomUrls,
    pub trusted_network: TrustedNetworkSettings,
    pub transport: Arc<ProxiedClient>,
    pub verifiers: VerifierStores,
    pub entropy: SharedEntropy,
    pub google: GoogleLogin,
}

// GoogleSSO's fixed defaults; a test points the discovery document at a local provider and allows its http
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoogleLogin {
    pub discovery_url: Option<String>,
    pub allow_insecure_http: bool,
}

// SAMLAuthHandler.build_login_redirect through B1625, behind a port so the entry can be driven without a toolkit
#[async_trait]
pub trait SamlLogin: Send + Sync {
    async fn login(
        &self,
        urls: &ProviderUrls,
        relay_state: &str,
    ) -> Result<LoginRedirect, SamlProviderError>;
}

#[async_trait]
impl SamlLogin for SamlProvider {
    async fn login(
        &self,
        urls: &ProviderUrls,
        relay_state: &str,
    ) -> Result<LoginRedirect, SamlProviderError> {
        Self::login(self, urls, relay_state).await
    }
}

// B1619's generators take a sized entropy source, so the state's shared one is handed over through this wrapper
#[derive(Clone)]
pub struct SharedEntropy(pub Arc<dyn VerifierEntropy>);

impl VerifierEntropy for SharedEntropy {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        self.0.fill(bytes)
    }
}

impl Default for SharedEntropy {
    fn default() -> Self {
        Self(Arc::new(OsEntropy))
    }
}
