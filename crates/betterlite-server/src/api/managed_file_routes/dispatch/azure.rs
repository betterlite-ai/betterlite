use super::{DeleteState, Failure, ProviderCall, ServerState, files_error, refused};
use crate::api::file_content_route::open::{NoCache, NoMaterializer};
use crate::redis_cloud_auth::{azure_http::AzureHttp, azure_runtime::ProductionClock};
use crate::shared_ports::secrets::azure::{EntraTokens, ProductionAzureTokens};
use betterlite_azure::azure_client_secret::provider::ProviderCache;
use betterlite_azure::azure_client_secret::transport::{Clock, Transport};
use betterlite_azure::azure_client_secret::{
    self, ClientSecretInput, SecretResolver, SecretSnapshot,
};
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::azure_files::client::{ClientSettings, Connection, Opened};
use betterlite_azure::azure_files::{self, Operation, Reply, error::AzureFilesError};
use betterlite_azure::azure_urls::{AuthParams, resolve_auth_environment};
use betterlite_azure::azure_username_password::UsernamePasswordInput;
use betterlite_azure::azure_username_password::provider::UsernamePasswordProvider;
use betterlite_azure::azure_username_password::transport::Transport as PasswordTransport;
use betterlite_azure::credentials::cache::RefreshProviderCache;
use betterlite_azure::credentials::source::{CallableTokenProvider as Provider, CredentialSources};
use betterlite_azure::credentials::source::{ProviderFailure, SourceFailure, TokenReply};
use betterlite_azure::endpoints::identity::client_identity;
use betterlite_azure::endpoints::projection::{ClientIdentity, LiteLlmParams, SessionKind};
use betterlite_azure::oidc_exchange::{self, AzureOidcExchange, OidcExchangeInput, transport};
use betterlite_config::sections::azure_default_chain::AzureCredentialType::DefaultAzureCredential;
use betterlite_core::api::file_provider_write::DeleteParams;
use betterlite_openai::files::records::FileDeleted;
use lru::LruCache;
use secrecy::{ExposeSecret as _, SecretString};
use std::error::Error;
use std::sync::{Arc, Mutex};
use tokio::{runtime::Handle, task::JoinSet};

mod tests;

pub(super) async fn delete(
    state: &DeleteState,
    call: ProviderCall,
    id: &str,
    params: DeleteParams<'_>,
) -> Result<FileDeleted, Failure> {
    let server = Arc::clone(&state.server);
    let init = state.azure.get_or_try_init(|| async {
        let runtime = Handle::current();
        let client = server.shared.client.clone();
        let http = Arc::new(AzureHttp { runtime, client });
        Grants::new(&server, http, Arc::new(ProductionClock))
    });
    let grants = Arc::clone(init.await.map_err(|error| refused(500, &error))?);
    let auth = authentication(&params);
    let identity = client_identity(call.api_key.as_ref(), true, &auth, None);
    let mut sources = Sources {
        server,
        grants,
        key: (identity, call.api_base.clone(), call.api_version.clone()),
        values: SecretSnapshot::default(),
    };
    let auth_environment = call
        .api_key
        .as_ref()
        .is_none_or(|key| key.expose_secret().is_empty())
        .then(|| resolve_auth_environment(auth.auth.clone(), &sources.server.shared.environment));
    let token = auth.azure_ad_token.as_ref();
    let prepared = SecretSnapshot::prepare(&sources, auth_environment.as_ref(), token).await;
    sources.values = prepared;
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || open(&sources.server, call, auth, &sources).map_err(open_error));
    let joined = tasks.join_next().await;
    let opened = joined.ok_or_else(|| refused(500, &"Azure client missing"))?;
    let client = opened.map_err(|error| refused(500, &error))??;
    match azure_files::call(&client, &state.server.shared.client, Operation::Delete(id)).await {
        Ok(Reply::Deleted(deleted)) => Ok(deleted),
        Ok(Reply::Object(_) | Reply::Page(_) | Reply::Content(_)) => {
            Err(refused(500, &"Expected a file deletion result"))
        }
        Err(AzureFilesError::Files { source }) => Err(files_error(source)),
        Err(error) => Err(refused(500, &error)),
    }
}

fn authentication(params: &DeleteParams<'_>) -> LiteLlmParams {
    let secret = |name: &str| params.credentials?.values.get(name).cloned();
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
    Connection {
        settings: ClientSettings {
            api_base: call.api_base,
            api_version: call.api_version,
            api_key: call.api_key,
        },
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

type ClientKey = (ClientIdentity, Option<String>, Option<String>);

pub(crate) struct Grants {
    exchange: AzureOidcExchange,
    host: String,
    clients: Mutex<ProviderCache>,
    users: Mutex<LruCache<ClientKey, Arc<UsernamePasswordProvider>>>,
    password_transport: Arc<dyn PasswordTransport>,
    clock: Arc<dyn Clock>,
}

impl Grants {
    pub(in crate::api::managed_file_routes) fn new<Http, Time>(
        server: &ServerState,
        http: Arc<Http>,
        clock: Arc<Time>,
    ) -> Result<Arc<Self>, oidc_exchange::OidcExchangeError>
    where
        Http: Transport + PasswordTransport + transport::Transport + 'static,
        Time: Clock + transport::Clock + 'static,
    {
        let settings = &server.config.sections;
        let oidc = settings.azure_oidc_exchange.clone();
        let env = server.shared.environment.clone();
        let password_transport = Arc::clone(&http);
        let oidc_http = Arc::clone(&http);
        let exchange = AzureOidcExchange::new(oidc, env, oidc_http, Arc::<Time>::clone(&clock))?;
        let service = settings.azure_client_secret.clone();
        let clients = ProviderCache::new(http, Arc::<Time>::clone(&clock), service);
        Ok(Arc::new(Self {
            exchange,
            host: settings.azure_oidc_exchange.azure_authority_host.clone(),
            clients: Mutex::new(clients),
            users: Mutex::new(LruCache::new(azure_client_secret::PROVIDER_CACHE_CAPACITY)),
            password_transport,
            clock,
        }))
    }
}

struct Sources {
    server: Arc<ServerState>,
    grants: Arc<Grants>,
    values: SecretSnapshot,
    key: ClientKey,
}

type Token<'call> = Arc<dyn Provider + 'call>;
type Source<'call> = Result<Token<'call>, SourceFailure>;

struct Grant<F>(F);

impl<F: Fn() -> Result<SecretString, E> + Send + Sync, E: Error> Provider for Grant<F> {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        let token = (self.0)().map_err(|error| ProviderFailure {
            class: "ClientAuthenticationError".to_owned(),
            message: error.to_string(),
        })?;
        Ok(TokenReply::Text(token))
    }
}

impl Sources {
    fn provider(&self, requested: &str, fallback: bool) -> Token<'static> {
        let mut environment = self.server.shared.environment.clone();
        if fallback {
            let kind = DefaultAzureCredential.as_str();
            environment.insert("AZURE_CREDENTIAL".to_owned(), kind.to_owned());
        }
        let tokens = ProductionAzureTokens { environment };
        let scope = requested.to_owned();
        Arc::new(EntraTokens { tokens, scope })
    }
}

impl SecretResolver for Sources {
    async fn get_secret_str(&self, reference: &str) -> Option<SecretString> {
        let shared = &self.server.shared;
        let lookup = &shared.live_secrets.lookup;
        lookup
            .get_secret_str(&shared.environment, reference, None)
            .await
            .ok()
            .flatten()
    }
}

impl CredentialSources for Sources {
    fn client_secret(&self, record: &ClientSecretRecord) -> Source<'_> {
        let input = ClientSecretInput {
            tenant_id: record.tenant_id.clone(),
            client_id: record.client_id.clone(),
            client_secret: record.client_secret.clone(),
            scope: Some(record.scope.clone()),
        };
        let mut cache = self.grants.clients.lock().map_err(invalid)?;
        let host = Some(self.grants.host.as_str());
        let client = cache
            .provider(&input, &self.values, host)
            .map_err(invalid)?;
        let grant = Grant(move || client.token().map(|reply| reply.token));
        Ok(Arc::new(grant))
    }

    fn username_password(&self, record: &UsernamePasswordRecord) -> Source<'_> {
        let input = UsernamePasswordInput {
            client_id: record.client_id.clone(),
            username: record.username.clone(),
            password: record.password.clone(),
            scope: Some(record.scope.clone()),
        };
        let grants = &self.grants;
        let mut users = grants.users.lock().map_err(invalid)?;
        let cached = users.try_get_or_insert(self.key.clone(), || {
            let http = Arc::clone(&grants.password_transport);
            let clock = Arc::clone(&grants.clock);
            UsernamePasswordProvider::new(&input, Some(&grants.host), http, clock).map(Arc::new)
        });
        let user = Arc::clone(cached.map_err(invalid)?);
        let grant = Grant(move || user.token().map(|reply| reply.token));
        Ok(Arc::new(grant))
    }

    fn sdk_refresh(&self, scope: &str) -> Source<'_> {
        Ok(self.provider(scope, false))
    }

    fn default_credential<'source>(&'source self, scope: &'source str) -> Option<Token<'source>> {
        Some(self.provider(scope, true))
    }

    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        let token = self.grants.exchange.token(input, &self.values);
        token.map_err(|error| SourceFailure {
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

fn open_error(error: AzureFilesError) -> Failure {
    match error {
        AzureFilesError::Endpoint { source } => refused(source.status().unwrap_or(500), &source),
        other @ (AzureFilesError::ClientMissing
        | AzureFilesError::NotAsyncClient
        | AzureFilesError::MissingCredentials
        | AzureFilesError::UnableToHandleAuth
        | AzureFilesError::TokenNotString { .. }
        | AzureFilesError::TokenProvider { .. }
        | AzureFilesError::MissingBaseUrl
        | AzureFilesError::BaseUrl { .. }
        | AzureFilesError::Header { .. }
        | AzureFilesError::Timeout { .. }
        | AzureFilesError::Files { .. }) => refused(500, &other),
    }
}
