use std::collections::BTreeMap;
use std::error::Error;
use std::sync::{Arc, Mutex};

use crate::api::ocr_wiring::azure::{Sources, TokenGrant};
use crate::redis_cloud_auth::azure_production::{KeptProvider, SdkAzureGrants, TokenCache};
use crate::redis_cloud_auth::{
    azure_http::AzureHttp,
    azure_runtime::{ProductionClock, ProductionHost, ThreadScheduler},
};
use crate::state::{ServerState, shared::Shared};
use betterlite_azure::azure_certificate::{assertion::RandomIds, credential::StdFiles};
use betterlite_azure::azure_client_secret::{
    ClientSecretInput,
    provider::ProviderCache,
    transport::{Clock, Transport},
};
use betterlite_azure::azure_default_chain::environment::ChainEnvironment;
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::azure_managed_identity::{
    environment::ManagedIdentityEnvironment, runtime::FsTokenFiles,
};
use betterlite_azure::azure_username_password::{
    UsernamePasswordInput, provider::UsernamePasswordProvider,
    transport::Transport as PasswordTransport,
};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, SourceFailure,
};
use betterlite_azure::oidc_exchange::{
    AzureOidcExchange, OidcExchangeError, OidcExchangeInput, transport as oidc,
};
use betterlite_config::sections::azure_default_chain::AzureCredentialType::DefaultAzureCredential;
use secrecy::SecretString;
use tokio::runtime::Handle;
use tokio::sync::{OnceCell, Semaphore};

use betterlite_config::sections::foundry_credentials::{
    API_BASE_VAR as FOUNDRY_API_BASE_VARIABLE, API_KEY_VAR as FOUNDRY_API_KEY_VARIABLE,
};
use betterlite_config::types::Config;
use betterlite_provider::azure_dispatch::call::{Composition, Globals};
use secrecy::ExposeSecret as _;

// the Azure composition the config builds; only the azure_ai adapter reads its startup map, since an Azure call reads its names per call
#[must_use]
pub fn build(config: &Config) -> Composition {
    let section = &config.sections.azure_provider_globals;
    let mut environment = BTreeMap::new();
    // the azure_ai adapter reads AZURE_AI_API_BASE and AZURE_AI_API_KEY from the same composition
    let foundry = &config.sections.foundry_credentials;
    if let Some(value) = &foundry.api_base {
        environment.insert(FOUNDRY_API_BASE_VARIABLE.to_owned(), value.clone());
    }
    if let Some(value) = &foundry.api_key {
        environment.insert(
            FOUNDRY_API_KEY_VARIABLE.to_owned(),
            value.expose_secret().to_owned(),
        );
    }
    let mut composition = Composition::from_environment(environment);
    composition.globals = Globals {
        api_base: section.globals.api_base.clone(),
        api_version: section.globals.api_version.clone(),
        api_key: section.globals.api_key.clone(),
        azure_key: section.globals.azure_key.clone(),
        headers: section.globals.headers.clone(),
        // the endpoints section already resolves litellm_settings.AZURE_DEFAULT_API_VERSION and its default
        azure_default_api_version: Some(
            config
                .sections
                .azure_endpoints
                .azure_default_api_version
                .clone(),
        ),
    };
    composition
}

pub struct Slot {
    pub(crate) grants: OnceCell<Arc<EmbeddingGrants>>,
    pub(crate) capacity: Arc<Semaphore>,
    pub(crate) sources: Option<Arc<dyn CredentialSources + Send + Sync>>,
    pub composition: Arc<Composition>,
}

impl Slot {
    // every Azure call the server prepares reads AZURE_API_KEY and its siblings through the shared live reader
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let mut composition = build(config);
        composition.live_secrets = Some(shared.live_secrets.clone());
        Self {
            composition: Arc::new(composition),
            sources: None,
            grants: OnceCell::new(),
            capacity: Arc::new(Semaphore::new(4)),
        }
    }
}

pub(crate) struct EmbeddingGrants {
    clients: Mutex<ProviderCache>,
    sdk: Arc<SdkAzureGrants<AzureHttp>>,
    passwords: Arc<dyn PasswordTransport>,
    clock: Arc<dyn Clock>,
    authority: String,
}

impl EmbeddingGrants {
    pub(crate) fn new<Http, Time>(
        server: &ServerState,
        http: Arc<Http>,
        clock: Arc<Time>,
    ) -> Result<Self, OidcExchangeError>
    where
        Http: Transport + PasswordTransport + oidc::Transport + 'static,
        Time: Clock + oidc::Clock + 'static,
    {
        let sections = &server.config.sections;
        let settings = sections.azure_oidc_exchange.clone();
        let authority = settings.azure_authority_host.clone();
        let exchange = AzureOidcExchange::new(
            settings,
            server.shared.environment.clone(),
            Arc::<Http>::clone(&http),
            Arc::<Time>::clone(&clock),
        )?;
        let cache = ProviderCache::new(
            Arc::<Http>::clone(&http),
            Arc::<Time>::clone(&clock),
            sections.azure_client_secret.clone(),
        );
        Ok(Self {
            clients: Mutex::new(cache),
            sdk: Arc::new(sdk_grants(server, exchange)),
            passwords: http,
            clock,
            authority,
        })
    }
}

pub(crate) struct EmbeddingSources<'call> {
    pub(crate) resolver: &'call Sources,
    pub(crate) grants: &'call EmbeddingGrants,
}

type Provider<'call> = Arc<dyn CallableTokenProvider + 'call>;

fn credential<T, E: Error>(result: Result<T, E>) -> Result<T, SourceFailure> {
    result.map_err(|_error| SourceFailure {
        class: "ValueError".to_owned(),
        status: None,
        message: "Invalid Azure credential".to_owned(),
    })
}

impl CredentialSources for EmbeddingSources<'_> {
    fn client_secret(&self, record: &ClientSecretRecord) -> Result<Provider<'_>, SourceFailure> {
        let input = ClientSecretInput {
            tenant_id: record.tenant_id.clone(),
            client_id: record.client_id.clone(),
            client_secret: record.client_secret.clone(),
            scope: Some(record.scope.clone()),
        };
        let host = Some(self.grants.authority.as_str());
        let mut clients = credential(self.grants.clients.lock())?;
        let client = credential(clients.provider(&input, self.resolver, host))?;
        drop(clients);
        Ok(Arc::new(TokenGrant(move || {
            client.token().ok().map(|reply| reply.token)
        })))
    }

    fn username_password(
        &self,
        record: &UsernamePasswordRecord,
    ) -> Result<Provider<'_>, SourceFailure> {
        let input = UsernamePasswordInput {
            client_id: record.client_id.clone(),
            username: record.username.clone(),
            password: record.password.clone(),
            scope: Some(record.scope.clone()),
        };
        let user = credential(UsernamePasswordProvider::new(
            &input,
            Some(&self.grants.authority),
            Arc::clone(&self.grants.passwords),
            Arc::clone(&self.grants.clock),
        ))?;
        Ok(Arc::new(TokenGrant(move || {
            user.token().ok().map(|reply| reply.token)
        })))
    }

    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        self.grants
            .sdk
            .exchange
            .token(input, self.resolver)
            .map_err(|error| SourceFailure {
                class: "AzureOpenAIError".to_owned(),
                status: error.status_code(),
                message: "Azure token exchange failed".to_owned(),
            })
    }

    fn sdk_refresh(&self, scope: &str) -> Result<Provider<'_>, SourceFailure> {
        self.resolver.refresh(&self.grants.sdk, scope, None)
    }

    fn default_credential<'source>(
        &'source self,
        scope: &'source str,
    ) -> Option<Provider<'source>> {
        self.resolver
            .refresh(&self.grants.sdk, scope, Some(DefaultAzureCredential))
            .ok()
    }
}

fn sdk_grants(server: &ServerState, exchange: AzureOidcExchange) -> SdkAzureGrants<AzureHttp> {
    let sections = &server.config.sections;
    let environment = &server.shared.environment;
    let chain = ChainEnvironment::from_settings(&sections.azure_default_chain, environment);
    let runtime = Handle::current();
    let http = AzureHttp {
        runtime: runtime.clone(),
        client: server.shared.client.clone(),
    };
    SdkAzureGrants {
        http: Arc::new(http),
        clock: Arc::new(ProductionClock),
        exchange,
        authority_host: environment.get("AZURE_AUTHORITY_HOST").cloned(),
        client_secrets: KeptProvider::default(),
        client_secret_settings: sections.azure_client_secret.clone(),
        chain_environment: chain,
        environment: ManagedIdentityEnvironment::from_lookup(environment),
        host: ProductionHost {
            environment: environment.clone(),
        },
        redactor: server.redactor.as_ref().clone(),
        scheduler: Box::new(ThreadScheduler { runtime }),
        token_files: FsTokenFiles,
        files: StdFiles,
        ids: Arc::new(RandomIds),
        default_tokens: TokenCache::default(),
        managed_identity_tokens: TokenCache::default(),
    }
}

mod tests;
