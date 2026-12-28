use crate::redis_cloud_auth::azure_http::AzureHttp;
use crate::redis_cloud_auth::azure_runtime::ProductionClock;
use crate::shared_ports::secrets::azure::{EntraTokens, ProductionAzureTokens};
use betterlite_azure::azure_client_secret::{
    ClientSecretInput, SecretResolver, provider::ProviderCache, transport::Transport,
};
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::azure_username_password::{
    UsernamePasswordInput, provider::UsernamePasswordProvider,
    transport::Transport as PasswordTransport,
};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, ProviderFailure, SourceFailure, TokenReply,
};
use betterlite_azure::oidc_exchange::{
    AzureOidcExchange, OidcExchangeInput, transport::Transport as OidcTransport,
};
use betterlite_config::sections::azure_default_chain::AzureCredentialType::DefaultAzureCredential;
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
use std::error::Error;
use std::sync::Arc;
use tokio::task::JoinSet;

use super::{DeleteState, Failure, ProviderCall, ServerState, files_error, refused};
use crate::api::file_content_route::open::{NoCache, NoMaterializer};

mod tests;

pub(super) async fn delete(
    state: &Arc<DeleteState>,
    call: ProviderCall,
    id: &str,
    params: DeleteParams<'_>,
) -> Result<FileDeleted, Failure> {
    let shared = Arc::clone(state);
    let auth = authentication(&params);
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || {
        let http = Arc::new(AzureHttp {
            runtime: Handle::current(),
            client: shared.server.shared.client.clone(),
        });
        let sources = Sources {
            state: &shared,
            http,
        };
        open(&shared.server, call, auth, &sources)
    });
    let joined = tasks.join_next().await;
    let opened = joined.ok_or_else(|| refused(500, &"Azure client missing"))?;
    let client = opened
        .map_err(|error| refused(500, &error))?
        .map_err(|error| match error {
            AzureFilesError::Endpoint { source } => {
                refused(source.status().unwrap_or(500), &source)
            }
            other => refused(500, &other),
        })?;
    let result =
        azure_files::call(&client, &state.server.shared.client, Operation::Delete(id)).await;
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

struct Sources<'call, Http> {
    state: &'call DeleteState,
    http: Arc<Http>,
}
type Token<'call> = Arc<dyn CallableTokenProvider + 'call>;
type Source<'call> = Result<Token<'call>, SourceFailure>;

struct Grant<F>(F);

impl<F, E> CallableTokenProvider for Grant<F>
where
    F: Fn() -> Result<SecretString, E> + Send + Sync,
    E: Error,
{
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        (self.0)()
            .map(TokenReply::Text)
            .map_err(|error| ProviderFailure {
                class: "ClientAuthenticationError".to_owned(),
                message: error.to_string(),
            })
    }
}

impl<Http> Sources<'_, Http> {
    fn provider(&self, scope: &str, fallback: bool) -> Token<'static> {
        let mut environment = self.state.server.shared.environment.clone();
        if fallback {
            let kind = DefaultAzureCredential.as_str();
            environment.insert("AZURE_CREDENTIAL".to_owned(), kind.to_owned());
        }
        Arc::new(EntraTokens {
            tokens: ProductionAzureTokens { environment },
            scope: scope.to_owned(),
        })
    }
}
impl<Http> SecretResolver for Sources<'_, Http> {
    fn get_secret_str(&self, reference: &str) -> Option<SecretString> {
        let shared = &self.state.server.shared;
        let lookup = &shared.live_secrets.lookup;
        let result = lookup.get_secret_str(&shared.environment, reference, None);
        result.ok().flatten()
    }
}
impl<Http: Transport + PasswordTransport + OidcTransport + 'static> CredentialSources
    for Sources<'_, Http>
{
    fn client_secret(&self, record: &ClientSecretRecord) -> Source<'_> {
        let sections = &self.state.server.config.sections;
        let host = sections.azure_oidc_exchange.azure_authority_host.as_str();
        let http = Arc::<Http>::clone(&self.http);
        let settings = sections.azure_client_secret.clone();
        let mut cache = ProviderCache::new(http, Arc::new(ProductionClock), settings);
        let input = ClientSecretInput {
            tenant_id: record.tenant_id.clone(),
            client_id: record.client_id.clone(),
            client_secret: record.client_secret.clone(),
            scope: Some(record.scope.clone()),
        };
        let client = cache.provider(&input, self, Some(host)).map_err(invalid)?;
        let fetch = move || client.token().map(|reply| reply.token);
        Ok(Arc::new(Grant(fetch)))
    }
    fn username_password(&self, record: &UsernamePasswordRecord) -> Source<'_> {
        let input = UsernamePasswordInput {
            client_id: record.client_id.clone(),
            username: record.username.clone(),
            password: record.password.clone(),
            scope: Some(record.scope.clone()),
        };
        let sections = &self.state.server.config.sections;
        let host = sections.azure_oidc_exchange.azure_authority_host.as_str();
        let http = Arc::<Http>::clone(&self.http);
        let clock = Arc::new(ProductionClock);
        let user =
            UsernamePasswordProvider::new(&input, Some(host), http, clock).map_err(invalid)?;
        let fetch = move || user.token().map(|reply| reply.token);
        Ok(Arc::new(Grant(fetch)))
    }
    fn sdk_refresh(&self, scope: &str) -> Source<'_> {
        Ok(self.provider(scope, false))
    }
    fn default_credential<'source>(&'source self, scope: &'source str) -> Option<Token<'source>> {
        Some(self.provider(scope, true))
    }
    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        let init = self.state.exchange.get_or_try_init(|| async {
            let server = &self.state.server;
            let settings = server.config.sections.azure_oidc_exchange.clone();
            let http = Arc::<Http>::clone(&self.http);
            let environment = server.shared.environment.clone();
            AzureOidcExchange::new(settings, environment, http, Arc::new(ProductionClock))
        });
        let exchange = Handle::current().block_on(init).map_err(invalid)?;
        exchange.token(input, self).map_err(|error| SourceFailure {
            class: "AzureOpenAIError".to_owned(),
            status: error.status_code(),
            message: error.to_string(),
        })
    }
}

fn invalid<Cause>(error: Cause) -> SourceFailure
where
    Cause: Error,
{
    SourceFailure {
        class: "ValueError".to_owned(),
        status: None,
        message: error.to_string(),
    }
}
