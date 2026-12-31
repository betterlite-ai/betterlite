use super::{Arc, Authorized, BTreeMap, CallableTokenProvider, EntraTokens, Handle, SecretString};
use crate::redis_cloud_auth::{azure_http::AzureHttp, azure_runtime::ProductionClock};
use crate::shared_ports::secrets::azure::ProductionAzureTokens;
use betterlite_azure::azure_client_secret::SecretResolver;
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{CredentialSources, SourceFailure};
use betterlite_azure::oidc_exchange::{AzureOidcExchange, OidcExchangeInput};
use betterlite_config::sections::azure_default_chain::AzureCredentialType as Kind;
use secrecy::ExposeSecret as _;

type Token<'a> = Arc<dyn CallableTokenProvider + 'a>;
type Source<'a> = Result<Token<'a>, SourceFailure>;

impl SecretResolver for Authorized {
    fn get_secret_str(&self, reference: &str) -> Option<SecretString> {
        let secrets = &self.server.shared.live_secrets.lookup;
        let result = secrets.get_secret_str(&self.environment, reference, None);
        result.ok().flatten()
    }
}
impl Authorized {
    fn credential(&self, kind: Kind) -> BTreeMap<String, String> {
        let mut environment = self.environment.clone();
        environment.insert("AZURE_CREDENTIAL".to_owned(), kind.as_str().to_owned());
        environment
    }
    fn grant(&self, audience: &str, environment: BTreeMap<String, String>) -> Token<'_> {
        let tokens = ProductionAzureTokens { environment };
        let scope = audience.to_owned();
        (self.provider)(EntraTokens { tokens, scope })
    }
}
impl CredentialSources for Authorized {
    fn client_secret(&self, record: &ClientSecretRecord) -> Source<'_> {
        let mut env = self.credential(Kind::ClientSecretCredential);
        env.insert("AZURE_CLIENT_ID".to_owned(), record.client_id.clone());
        env.insert("AZURE_TENANT_ID".to_owned(), record.tenant_id.clone());
        let secret = record.client_secret.expose_secret().to_owned();
        env.insert("AZURE_CLIENT_SECRET".to_owned(), secret);
        Ok(self.grant(&record.scope, env))
    }
    fn username_password(&self, record: &UsernamePasswordRecord) -> Source<'_> {
        // Only the environment link reads password fields. A host tenant would select its secret or certificate first.
        let mut env = self.credential(Kind::DefaultAzureCredential);
        env.remove("AZURE_TENANT_ID");
        let filter = "environmentcredential".to_owned();
        env.insert("AZURE_TOKEN_CREDENTIALS".to_owned(), filter);
        env.insert("AZURE_CLIENT_ID".to_owned(), record.client_id.clone());
        env.insert("AZURE_USERNAME".to_owned(), record.username.clone());
        let password = record.password.expose_secret().to_owned();
        env.insert("AZURE_PASSWORD".to_owned(), password);
        Ok(self.grant(&record.scope, env))
    }
    fn sdk_refresh(&self, scope: &str) -> Source<'_> {
        Ok(self.grant(scope, self.environment.clone()))
    }
    fn default_credential<'a>(&'a self, scope: &'a str) -> Option<Token<'a>> {
        Some(self.grant(scope, self.credential(Kind::DefaultAzureCredential)))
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
