use crate::redis_cloud_auth::azure_http::AzureHttp;
use crate::redis_cloud_auth::azure_runtime::ProductionClock;
use crate::shared_ports::secrets::azure::{EntraTokens, ProductionAzureTokens};
use betterlite_azure::azure_client_secret::SecretResolver;
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, SourceFailure,
};
use betterlite_azure::oidc_exchange::{AzureOidcExchange, OidcExchangeInput};
use betterlite_config::sections::azure_default_chain::AzureCredentialType::{
    ClientSecretCredential, DefaultAzureCredential, UsernamePasswordCredential,
};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;

use betterlite_azure::azure_files::client::{ClientSettings, Connection, Opened};
use betterlite_azure::azure_files::error::AzureFilesError;
use betterlite_azure::azure_files::{self, Operation, Reply};
use betterlite_azure::azure_urls::AuthParams;
use betterlite_azure::credentials::cache::RefreshProviderCache;
use betterlite_azure::endpoints::projection::{LiteLlmParams, SessionKind};
use betterlite_core::api::file_provider_write::DeleteParams;
use betterlite_openai::files::records::FileDeleted;
use std::sync::Arc;
use tokio::task::JoinSet;

use super::{Failure, ProviderCall, ServerState, files_error, refused};
use crate::api::file_content_route::open::{NoCache, NoMaterializer};

mod tests;

pub(super) async fn delete(
    server: &Arc<ServerState>,
    call: ProviderCall,
    id: &str,
    params: DeleteParams<'_>,
) -> Result<FileDeleted, Failure> {
    let state = Arc::clone(server);
    let auth = authentication(&params);
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || open(&state, call, auth, &Sources(&state)));
    let joined = tasks.join_next().await;
    let opened = joined.ok_or_else(|| refused(500, &"Azure client missing"))?;
    let client = opened
        .map_err(|error| refused(500, &error))?
        .map_err(|error| refused(500, &error))?;
    let result = azure_files::call(&client, &server.shared.client, Operation::Delete(id)).await;
    match result {
        Ok(Reply::Deleted(deleted)) => Ok(deleted),
        Ok(Reply::Object(_) | Reply::Page(_) | Reply::Content(_)) => {
            Err(refused(500, &"Expected a file deletion result"))
        }
        Err(AzureFilesError::Files { source }) => Err(files_error(source)),
        Err(error) => Err(refused(500, &error)),
    }
}

fn authentication(params: &DeleteParams<'_>) -> LiteLlmParams {
    let auth = params.credentials;
    let secret = |name: &str| auth.and_then(|entry| entry.values.get(name)).cloned();
    let text = |name: &str| secret(name).map(|value| value.expose_secret().to_owned());
    LiteLlmParams {
        azure_ad_token: secret("azure_ad_token"),
        auth: AuthParams {
            tenant_id: text("tenant_id"),
            client_id: text("client_id"),
            client_secret: secret("client_secret"),
            azure_username: text("azure_username"),
            azure_password: secret("azure_password"),
            azure_scope: text("azure_scope"),
        },
        max_retries: None,
        timeout: None,
    }
}

fn open(
    server: &ServerState,
    call: ProviderCall,
    params: LiteLlmParams,
    sources: &dyn CredentialSources,
) -> Result<Opened, AzureFilesError> {
    let sections = &server.config.sections;
    let settings = ClientSettings {
        api_base: call.api_base,
        api_version: call.api_version,
        api_key: call.api_key,
    };
    Connection {
        settings,
        params,
        is_async: true,
        supplied: None,
        provider: None,
        session: SessionKind::Dedicated,
        endpoints: &sections.azure_endpoints,
        environment: &server.shared.environment,
        sources,
        refresh_enabled: sections.azure_credentials.enable_azure_ad_token_refresh,
        cache: &mut NoCache,
        materializer: &NoMaterializer,
        refresh: &mut RefreshProviderCache::new(sources),
    }
    .open()
}

struct Sources<'call>(&'call ServerState);
type Token<'call> = Arc<dyn CallableTokenProvider + 'call>;
type Source<'call> = Result<Token<'call>, SourceFailure>;

enum Grant<'auth> {
    Client(&'auth ClientSecretRecord),
    User(&'auth UsernamePasswordRecord),
    Refresh,
    Default,
}
impl Sources<'_> {
    fn provider(&self, scope: &str, grant: Grant<'_>) -> Token<'static> {
        let mut tokens = ProductionAzureTokens {
            environment: self.0.shared.environment.clone(),
        };
        let mut set = |key: &str, value: &str| {
            tokens.environment.insert(key.to_owned(), value.to_owned());
        };
        match grant {
            Grant::Client(record) => {
                set("AZURE_CREDENTIAL", ClientSecretCredential.as_str());
                set("AZURE_CLIENT_ID", &record.client_id);
                set("AZURE_TENANT_ID", &record.tenant_id);
                set("AZURE_CLIENT_SECRET", record.client_secret.expose_secret());
            }
            Grant::User(record) => {
                set("AZURE_CREDENTIAL", UsernamePasswordCredential.as_str());
                set("AZURE_CLIENT_ID", &record.client_id);
                set("AZURE_USERNAME", &record.username);
                set("AZURE_PASSWORD", record.password.expose_secret());
            }
            Grant::Refresh => {}
            Grant::Default => set("AZURE_CREDENTIAL", DefaultAzureCredential.as_str()),
        }
        Arc::new(EntraTokens {
            tokens,
            scope: scope.to_owned(),
        })
    }
}
impl SecretResolver for Sources<'_> {
    fn get_secret_str(&self, reference: &str) -> Option<SecretString> {
        let shared = &self.0.shared;
        let lookup = &shared.live_secrets.lookup;
        let result = lookup.get_secret_str(&shared.environment, reference, None);
        result.ok().flatten()
    }
}
impl CredentialSources for Sources<'_> {
    fn client_secret(&self, record: &ClientSecretRecord) -> Source<'_> {
        Ok(self.provider(&record.scope, Grant::Client(record)))
    }
    fn username_password(&self, record: &UsernamePasswordRecord) -> Source<'_> {
        Ok(self.provider(&record.scope, Grant::User(record)))
    }
    fn sdk_refresh(&self, scope: &str) -> Source<'_> {
        Ok(self.provider(scope, Grant::Refresh))
    }
    fn default_credential<'source>(&'source self, scope: &'source str) -> Option<Token<'source>> {
        Some(self.provider(scope, Grant::Default))
    }
    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        let settings = &self.0.config.sections.azure_oidc_exchange;
        let environment = self.0.shared.environment.clone();
        let http = AzureHttp {
            runtime: Handle::current(),
            client: self.0.shared.client.clone(),
        };
        let clock = Arc::new(ProductionClock);
        AzureOidcExchange::new(settings.clone(), environment, Arc::new(http), clock)
            .and_then(|exchange| exchange.token(input, self))
            .map_err(|error| SourceFailure {
                class: "AzureOpenAIError".to_owned(),
                status: error.status_code(),
                message: error.to_string(),
            })
    }
}
