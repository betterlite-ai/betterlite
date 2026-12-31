use std::collections::BTreeMap;
use std::error::Error;
use std::sync::{Arc, Mutex};

use crate::api::ocr_wiring::azure::{Sources, TokenGrant};
use crate::redis_cloud_auth::azure_http::AzureIo;
use crate::state::{ServerState, shared::Shared};
use betterlite_azure::azure_client_secret::{
    ClientSecretInput, provider::ProviderCache, transport::Clock,
};
use betterlite_azure::azure_default_chain::{
    chain::{Chain, Link, LinkInner},
    error::DefaultChainError as ChainError,
    grant::{ChainToken, ClientSecretRecord, Grant, LinkError, UsernamePasswordRecord},
    provider::ProviderInner,
};
use betterlite_azure::azure_username_password::{
    UsernamePasswordInput, provider::UsernamePasswordProvider,
};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, SourceFailure,
};
use betterlite_azure::oidc_exchange::{
    AzureOidcExchange, OidcExchangeError, OidcExchangeInput, transport as oidc,
};
use betterlite_config::sections::azure_default_chain::AzureCredentialType::DefaultAzureCredential;
use secrecy::SecretString;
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
    pub(crate) exchange: AzureOidcExchange,
    pub(crate) http: Arc<dyn AzureIo>,
    pub(crate) clock: Arc<dyn Clock>,
    authority: String,
}

impl EmbeddingGrants {
    pub(crate) fn new<Time: Clock + oidc::Clock + 'static>(
        server: &ServerState,
        http: Arc<dyn AzureIo>,
        clock: Arc<Time>,
    ) -> Result<Self, OidcExchangeError> {
        let sections = &server.config.sections;
        let settings = &sections.azure_oidc_exchange;
        let exchange = AzureOidcExchange::new(
            settings.clone(),
            server.shared.environment.clone(),
            Arc::<dyn AzureIo>::clone(&http),
            Arc::<Time>::clone(&clock),
        )?;
        let cache = ProviderCache::new(
            Arc::<dyn AzureIo>::clone(&http),
            Arc::<Time>::clone(&clock),
            sections.azure_client_secret.clone(),
        );
        Ok(Self {
            clients: Mutex::new(cache),
            exchange,
            http,
            clock,
            authority: settings.azure_authority_host.clone(),
        })
    }
}

pub(crate) struct EmbeddingSources {
    pub(crate) resolver: Sources,
    pub(crate) grants: Arc<EmbeddingGrants>,
}

type Provider<'call> = Arc<dyn CallableTokenProvider + 'call>;
type Built<'call> = Result<Provider<'call>, SourceFailure>;

fn credential<T, E: Error>(result: Result<T, E>) -> Result<T, SourceFailure> {
    result.map_err(|_error| SourceFailure {
        class: "ValueError".to_owned(),
        status: None,
        message: "Invalid Azure credential".to_owned(),
    })
}

impl CredentialSources for EmbeddingSources {
    fn client_secret(&self, record: &ClientSecretRecord) -> Built<'_> {
        let input = ClientSecretInput {
            tenant_id: record.tenant_id.clone(),
            client_id: record.client_id.clone(),
            client_secret: record.client_secret.clone(),
            scope: Some(record.scope.clone()),
        };
        let host = Some(self.grants.authority.as_str());
        let mut clients = credential(self.grants.clients.lock())?;
        let client = credential(clients.provider(&input, &self.resolver, host))?;
        drop(clients);
        let provider = TokenGrant(move || client.token().ok().map(|reply| reply.token));
        Ok(Arc::new(provider))
    }

    fn username_password(&self, record: &UsernamePasswordRecord) -> Built<'_> {
        let input = UsernamePasswordInput {
            client_id: record.client_id.clone(),
            username: record.username.clone(),
            password: record.password.clone(),
            scope: Some(record.scope.clone()),
        };
        let user = credential(UsernamePasswordProvider::new(
            &input,
            Some(&self.grants.authority),
            Arc::<dyn AzureIo>::clone(&self.grants.http),
            Arc::clone(&self.grants.clock),
        ))?;
        let provider = TokenGrant(move || user.token().ok().map(|reply| reply.token));
        Ok(Arc::new(provider))
    }

    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        self.grants
            .exchange
            .token(input, &self.resolver)
            .map_err(|error| SourceFailure {
                class: "AzureOpenAIError".to_owned(),
                status: error.status_code(),
                message: "Azure token exchange failed".to_owned(),
            })
    }

    fn sdk_refresh(&self, scope: &str) -> Built<'_> {
        self.resolver.refresh(&self.grants, scope, None)
    }

    fn default_credential<'call>(&'call self, scope: &'call str) -> Option<Provider<'call>> {
        let default = Some(DefaultAzureCredential);
        self.resolver.refresh(&self.grants, scope, default).ok()
    }
}

// Chain::token logs each failed link. Discard endpoint text before it reaches that boundary.
struct SafeGrant<G>(G);
impl<G: Grant> Grant for SafeGrant<G> {
    fn token(&self) -> Result<ChainToken, LinkError> {
        self.0.token().map_err(|mut failure| {
            let (LinkError::Unavailable(text) | LinkError::Authentication(text)) = &mut failure;
            text.clear();
            failure
        })
    }
}

pub(crate) fn sdk_token<G: Grant>(provider: ProviderInner<G>) -> Option<SecretString> {
    let protect = |inner| match inner {
        LinkInner::Ready(grant) => LinkInner::Ready(SafeGrant(grant)),
        LinkInner::Unavailable(message) => LinkInner::Unavailable(message),
    };
    let chain = match provider {
        ProviderInner::Single(grant) => return Some(grant.token().ok()?.token),
        ProviderInner::Chain(chain) => chain,
    };
    let links = chain.links.into_iter().map(|link| match link {
        Link::Environment(inner) => Link::Environment(protect(inner)),
        Link::Workload(inner) => Link::Workload(protect(inner)),
        Link::ManagedIdentity(grant) => Link::ManagedIdentity(SafeGrant(grant)),
    });
    let safe = Chain {
        name: chain.name,
        links: links.collect(),
        warnings: chain.warnings,
    };
    Some(safe.token().ok()?.token)
}

pub(crate) fn construction(error: &ChainError, io_failure: bool) -> SourceFailure {
    let class = match error {
        ChainError::Construction { .. } if io_failure => "OSError",
        ChainError::InvalidFilter { .. } | ChainError::Construction { .. } => "ValueError",
        ChainError::MissingEnvironment { .. } => "KeyError",
        ChainError::MissingArguments { .. } => "TypeError",
        ChainError::UnsupportedFilter { .. }
        | ChainError::Credential { .. }
        | ChainError::Exhausted { .. } => "RuntimeError",
    };
    SourceFailure {
        class: class.to_owned(),
        status: None,
        message: "Cannot construct Azure credential".to_owned(),
    }
}

mod tests;
