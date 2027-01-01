use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use crate::api::ocr_wiring::azure::{Sources, TokenGrant};
use crate::redis_cloud_auth::azure_http::AzureIo;
use crate::state::{ServerState, shared::Shared};
use betterlite_azure::{
    azure_arc_identity::{ArcHost, ArcPlatform},
    azure_certificate::CertificateError::{PasswordRequired, PasswordUnexpected},
    azure_certificate::{assertion::IdSource, credential::FileReader},
    azure_client_secret::{ClientSecretInput, provider::ProviderCache, transport::Clock},
    azure_default_chain::{
        environment::ChainEnvironment as Env,
        error::DefaultChainError as ChainError,
        grant::{ClientSecretRecord, Grant, Grants, UsernamePasswordRecord},
        plan::missing_workload_arguments,
        provider::{ProviderInner, ProviderRequest, get_azure_ad_token_provider},
        selection::{Selection, selection},
    },
    azure_managed_identity::environment::ManagedIdentityEnvironment as Managed,
    azure_managed_identity::runtime::{Scheduler, TokenFiles},
    azure_managed_identity::selection::select,
    azure_username_password::{UsernamePasswordInput, provider::UsernamePasswordProvider},
    credentials::source::{CallableTokenProvider, CredentialSources, SourceFailure},
    oidc_exchange::{AzureOidcExchange, OidcExchangeError, OidcExchangeInput, transport as oidc},
};
use betterlite_config::sections::azure_default_chain::AzureCredentialType as Kind;
use betterlite_config::sections::foundry_credentials::{
    API_BASE_VAR as FOUNDRY_API_BASE_VARIABLE, API_KEY_VAR as FOUNDRY_API_KEY_VARIABLE,
};
use betterlite_config::types::Config;
use betterlite_provider::azure_dispatch::call::{Composition, Globals};
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use tokio::sync::{OnceCell, Semaphore};
use tokio::time::Instant;
use tracing::dispatcher::{Dispatch, with_default};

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
    pub grants: OnceCell<Arc<EmbeddingGrants>>,
    pub capacity: Arc<Semaphore>,
    pub sources: Option<Arc<dyn CredentialSources + Send + Sync>>,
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

pub(crate) struct Sdk {
    pub(crate) host: fn(BTreeMap<String, String>) -> Box<dyn ArcHost>,
    pub(crate) files: Arc<dyn FileReader>,
    pub(crate) tokens: Arc<dyn TokenFiles>,
    pub(crate) ids: Arc<dyn IdSource>,
    pub(crate) scheduler: Arc<dyn Scheduler>,
}

// The Arc protocol asks the host for time. All embedding grants share the injected clock.
pub(crate) struct ClockedHost<'call>(pub(crate) Box<dyn ArcHost>, pub(crate) &'call dyn Clock);
impl ArcHost for ClockedHost<'_> {
    fn platform(&self) -> ArcPlatform {
        self.0.platform()
    }
    fn environment(&self, name: &str) -> Option<String> {
        self.0.environment(name)
    }
    fn program_data(&self) -> String {
        self.0.program_data()
    }
    fn program_files(&self) -> String {
        self.0.program_files()
    }
    fn file_size(&self, path: &str) -> io::Result<u64> {
        self.0.file_size(path)
    }
    fn read_text(&self, path: &str) -> io::Result<String> {
        self.0.read_text(path)
    }
    fn now_unix_seconds(&self) -> i64 {
        self.1.now_unix_seconds()
    }
}

pub struct EmbeddingGrants {
    pub(crate) sdk: Sdk,
    clients: Mutex<ProviderCache>,
    exchange: AzureOidcExchange,
    pub(crate) oidc_clock: Arc<dyn oidc::Clock>,
    pub(crate) http: Arc<dyn AzureIo>,
    pub(crate) clock: Arc<dyn Clock>,
    authority: String,
}
impl EmbeddingGrants {
    pub(crate) fn new<Time>(
        server: &ServerState,
        http: Arc<dyn AzureIo>,
        clock: Arc<Time>,
        sdk: Sdk,
    ) -> Result<Self, OidcExchangeError>
    where
        Time: Clock + oidc::Clock + 'static,
    {
        let sections = &server.config.sections;
        let settings = &sections.azure_oidc_exchange;
        let env = server.shared.environment.clone();
        let (oidc, timer) = (Arc::clone(&http), Arc::clone(&clock));
        let exchange = AzureOidcExchange::new(settings.clone(), env, oidc, timer)?;
        let (service, transport) = (sections.azure_client_secret.clone(), Arc::clone(&http));
        let cache = ProviderCache::new(transport, Arc::<Time>::clone(&clock), service);
        Ok(Self {
            sdk,
            clients: Mutex::new(cache),
            exchange,
            oidc_clock: Arc::<Time>::clone(&clock),
            http,
            clock,
            authority: settings.azure_authority_host.clone(),
        })
    }
}

pub(crate) fn uses_host(env: &Env, mi: &Managed, ty: Option<Kind>) -> Result<bool, SourceFailure> {
    let pick = ty.or(env.credential);
    let kind = pick.unwrap_or_else(|| env.infer_credential_type());
    let identity = || valid(select(mi, env.client_id.as_deref(), false));
    if kind == Kind::DefaultAzureCredential {
        if matches!(valid(selection(&env.token_credentials))?, Selection::All) {
            identity()?;
        }
        return Ok(true);
    }
    let deploy = kind == Kind::DeploymentIdentityCredential;
    if deploy || (kind == Kind::ManagedIdentityCredential && env.client_id.is_some()) {
        let explicit = deploy && missing_workload_arguments(env).is_empty();
        return Ok(explicit || identity()?.workload.is_some());
    }
    Ok(kind == Kind::WorkloadIdentityCredential)
}

pub(crate) struct EmbeddingSources {
    pub(crate) live: Sources,
    pub(crate) grants: Arc<EmbeddingGrants>,
    pub(crate) end: Instant,
}
type Provider<'call> = Arc<dyn CallableTokenProvider + 'call>;
pub(crate) type Built<'call> = Result<Provider<'call>, SourceFailure>;
const UNAVAILABLE: &str = "Azure credential unavailable";
pub(crate) fn valid<T, E>(result: Result<T, E>) -> Result<T, SourceFailure> {
    result.map_err(|_error| SourceFailure {
        class: "ValueError".to_owned(),
        status: None,
        message: UNAVAILABLE.to_owned(),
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
        let mut clients = valid(self.grants.clients.lock())?;
        let client = valid(clients.provider(&input, &self.live.values, host))?;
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
        let http = Arc::clone(&self.grants.http);
        let clock = Arc::clone(&self.grants.clock);
        let host = Some(self.grants.authority.as_str());
        let user = valid(UsernamePasswordProvider::new(&input, host, http, clock))?;
        let provider = TokenGrant(move || user.token().ok().map(|reply| reply.token));
        Ok(Arc::new(provider))
    }
    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        let result = self.grants.exchange.token(input, &self.live.values);
        result.map_err(|error| SourceFailure {
            class: "AzureOpenAIError".to_owned(),
            status: error.status_code(),
            message: UNAVAILABLE.to_owned(),
        })
    }
    fn sdk_refresh(&self, scope: &str) -> Built<'_> {
        self.refresh(scope, None)
    }
    fn default_credential<'call>(&'call self, scope: &'call str) -> Option<Provider<'call>> {
        self.refresh(scope, Some(Kind::DefaultAzureCredential)).ok()
    }
}

pub(crate) fn issue<G>(request: &ProviderRequest<'_, '_, G>) -> Built<'static>
where
    G: Grants,
{
    let provider = get_azure_ad_token_provider(request).map_err(|error| construction(&error))?;
    let token = sdk_token(provider.inner);
    Ok(Arc::new(TokenGrant(move || token.clone())))
}
// The SDK chain logs arbitrary endpoint bodies. Isolate that call and report just the failing link.
pub(crate) fn sdk_token<G>(provider: ProviderInner<G>) -> Option<SecretString>
where
    G: Grant,
{
    let chain = match provider {
        ProviderInner::Single(grant) => return Some(grant.token().ok()?.token),
        ProviderInner::Chain(chain) => chain,
    };
    let result = with_default(&Dispatch::none(), || chain.token());
    if let Err(failure) = &result
        && let Some((name, _)) = failure.attempted.last()
    {
        tracing::warn!("Azure authentication failed for {name}");
    }
    result.ok().map(|reply| reply.token)
}

fn construction(error: &ChainError) -> SourceFailure {
    // NativeGrants stores only the display form of certificate failures in the chain error.
    let passwords = [PasswordRequired, PasswordUnexpected].map(|kind| kind.to_string());
    let read = "unable to read the certificate file ";
    let class = match error {
        ChainError::Construction { message } if passwords.contains(message) => "TypeError",
        ChainError::Construction { message } if message.starts_with(read) => "OSError",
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
        message: UNAVAILABLE.to_owned(),
    }
}

mod tests;
