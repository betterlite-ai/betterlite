use super::{Arc, Authorized, CallableTokenProvider, EntraTokens, Handle, SecretString};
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
        secrets
            .get_secret_str(&self.environment, reference, None)
            .ok()
            .flatten()
    }
}
impl Authorized {
    fn grant(&self, audience: &str, fields: &[(&str, &str)]) -> Token<'_> {
        let mut environment = self.environment.clone();
        for (key, value) in fields {
            environment.insert((*key).to_owned(), (*value).to_owned());
        }
        let tokens = ProductionAzureTokens { environment };
        let scope = audience.to_owned();
        (self.provider)(EntraTokens { tokens, scope })
    }
}
impl CredentialSources for Authorized {
    fn client_secret(&self, record: &ClientSecretRecord) -> Source<'_> {
        let kind = Kind::ClientSecretCredential.as_str();
        let fields: [(&str, &str); 4] = [
            ("AZURE_CREDENTIAL", kind),
            ("AZURE_CLIENT_ID", &record.client_id),
            ("AZURE_TENANT_ID", &record.tenant_id),
            ("AZURE_CLIENT_SECRET", record.client_secret.expose_secret()),
        ];
        Ok(self.grant(&record.scope, &fields))
    }
    fn username_password(&self, record: &UsernamePasswordRecord) -> Source<'_> {
        let kind = Kind::UsernamePasswordCredential.as_str();
        let fields: [(&str, &str); 4] = [
            ("AZURE_CREDENTIAL", kind),
            ("AZURE_CLIENT_ID", &record.client_id),
            ("AZURE_USERNAME", &record.username),
            ("AZURE_PASSWORD", record.password.expose_secret()),
        ];
        Ok(self.grant(&record.scope, &fields))
    }
    fn sdk_refresh(&self, scope: &str) -> Source<'_> {
        Ok(self.grant(scope, &[]))
    }
    fn default_credential<'a>(&'a self, scope: &'a str) -> Option<Token<'a>> {
        let kind = Kind::DefaultAzureCredential.as_str();
        Some(self.grant(scope, &[("AZURE_CREDENTIAL", kind)]))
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
