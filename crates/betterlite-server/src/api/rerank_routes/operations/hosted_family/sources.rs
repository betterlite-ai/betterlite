use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, SourceFailure,
};
use betterlite_azure::oidc_exchange::OidcExchangeInput;
use betterlite_foundry::chat::sources::NoSources;
use secrecy::{ExposeSecret as _, SecretString};

use crate::shared_ports::secrets::azure::{EntraTokens, ProductionAzureTokens};

type Provider<'call> = Arc<dyn CallableTokenProvider + 'call>;
type Environment = BTreeMap<String, String>;
pub(super) struct Sources<'call>(pub(super) &'call Environment);

fn provider(mut env: Environment, scope: &str, values: &[(&str, &str)]) -> Provider<'static> {
    for &(name, value) in values {
        env.insert(name.to_owned(), value.to_owned());
    }
    Arc::new(EntraTokens {
        tokens: ProductionAzureTokens { environment: env },
        scope: scope.to_owned(),
    })
}

impl CredentialSources for Sources<'_> {
    fn client_secret(&self, record: &ClientSecretRecord) -> Result<Provider<'_>, SourceFailure> {
        let values = [
            ("AZURE_CREDENTIAL", "ClientSecretCredential"),
            ("AZURE_TENANT_ID", record.tenant_id.as_str()),
            ("AZURE_CLIENT_ID", record.client_id.as_str()),
            ("AZURE_CLIENT_SECRET", record.client_secret.expose_secret()),
        ];
        Ok(provider(self.0.clone(), &record.scope, &values))
    }

    fn username_password(
        &self,
        record: &UsernamePasswordRecord,
    ) -> Result<Provider<'_>, SourceFailure> {
        // Limit the chain to the password grant and discover the tenant from the account.
        let mut env = self.0.clone();
        env.remove("AZURE_TENANT_ID");
        let values = [
            ("AZURE_CREDENTIAL", "DefaultAzureCredential"),
            ("AZURE_TOKEN_CREDENTIALS", "EnvironmentCredential"),
            ("AZURE_CLIENT_ID", record.client_id.as_str()),
            ("AZURE_USERNAME", record.username.as_str()),
            ("AZURE_PASSWORD", record.password.expose_secret()),
        ];
        Ok(provider(env, &record.scope, &values))
    }

    fn sdk_refresh(&self, scope: &str) -> Result<Provider<'_>, SourceFailure> {
        Ok(provider(self.0.clone(), scope, &[]))
    }

    fn default_credential<'call>(&'call self, scope: &'call str) -> Option<Provider<'call>> {
        let values = [("AZURE_CREDENTIAL", "DefaultAzureCredential")];
        Some(provider(self.0.clone(), scope, &values))
    }

    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        NoSources.oidc(input)
    }
}
