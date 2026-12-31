use super::{Arc, Authorized, AzureHttp, Handle, SecretString};
use crate::redis_cloud_auth::azure_runtime::ProductionClock;
use betterlite_azure::azure_client_secret::{
    ClientSecretInput, SecretResolver, provider::ProviderCache,
};
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::azure_username_password::{
    UsernamePasswordError, UsernamePasswordInput, provider::UsernamePasswordProvider,
};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, ProviderFailure, SourceFailure, TokenReply,
};
use betterlite_azure::oidc_exchange::{AzureOidcExchange, OidcExchangeInput};
use betterlite_foundry::chat::sources::NoSources;

type Token<'a> = Arc<dyn CallableTokenProvider + 'a>;
type Source<'a> = Result<Token<'a>, SourceFailure>;

impl SecretResolver for Authorized {
    fn get_secret_str(&self, reference: &str) -> Option<SecretString> {
        let secrets = &self.server.shared.live_secrets.lookup;
        let result = secrets.get_secret_str(&self.environment, reference, None);
        result.ok().flatten()
    }
}
struct Issued(SecretString);
impl CallableTokenProvider for Issued {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        Ok(TokenReply::Text(self.0.clone()))
    }
}
fn unavailable<Error>(error: Error) -> SourceFailure
where
    UsernamePasswordError: From<Error>,
{
    let status = UsernamePasswordError::from(error).wire_status();
    SourceFailure {
        class: "ClientAuthenticationError".to_owned(),
        status,
        message: "agent token unavailable".to_owned(),
    }
}
impl CredentialSources for Authorized {
    fn client_secret(&self, record: &ClientSecretRecord) -> Source<'_> {
        let input = ClientSecretInput {
            tenant_id: record.tenant_id.clone(),
            client_id: record.client_id.clone(),
            client_secret: record.client_secret.clone(),
            scope: Some(record.scope.clone()),
        };
        let settings = &self.server.config.sections;
        let mut providers = ProviderCache::new(
            Arc::clone(&self.client),
            Arc::new(ProductionClock),
            settings.azure_client_secret.clone(),
        );
        let host = settings.azure_oidc_exchange.azure_authority_host.as_str();
        let client = providers
            .provider(&input, self, Some(host))
            .map_err(unavailable)?;
        Ok(Arc::new(Issued(client.token().map_err(unavailable)?.token)))
    }
    fn username_password(&self, record: &UsernamePasswordRecord) -> Source<'_> {
        let input = UsernamePasswordInput {
            client_id: record.client_id.clone(),
            username: record.username.clone(),
            password: record.password.clone(),
            scope: Some(record.scope.clone()),
        };
        let settings = &self.server.config.sections;
        let host = &settings.azure_oidc_exchange.azure_authority_host;
        let user = UsernamePasswordProvider::new(
            &input,
            Some(host),
            Arc::clone(&self.password),
            Arc::new(ProductionClock),
        )
        .map_err(unavailable)?;
        Ok(Arc::new(Issued(user.token().map_err(unavailable)?.token)))
    }
    // AgentSecrets selects only explicit grants. It never falls back to the server's own identity.
    fn sdk_refresh(&self, scope: &str) -> Source<'_> {
        NoSources.sdk_refresh(scope)
    }
    fn default_credential<'a>(&'a self, scope: &'a str) -> Option<Token<'a>> {
        NoSources.default_credential(scope)
    }
    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        let http = AzureHttp {
            runtime: Handle::current(),
            client: self.server.shared.client.clone(),
        };
        AzureOidcExchange::new(
            self.server.config.sections.azure_oidc_exchange.clone(),
            self.environment.clone(),
            Arc::new(http),
            Arc::new(ProductionClock),
        )
        .and_then(|exchange| exchange.token(input, self))
        .map_err(|error| SourceFailure {
            class: "AzureOpenAIError".to_owned(),
            status: error.status_code(),
            message: error.to_string(),
        })
    }
}
