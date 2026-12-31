use std::collections::BTreeMap;
use std::io::Error as IoError;
use std::sync::{Arc, Mutex};

use betterlite_azure::azure_certificate::assertion::RandomIds;
use betterlite_azure::azure_certificate::credential::StdFiles;
use betterlite_azure::azure_client_secret::provider::ProviderCache;
use betterlite_azure::azure_default_chain::environment::ChainEnvironment;
use betterlite_azure::azure_default_chain::error::DefaultChainError;
use betterlite_azure::azure_default_chain::native::NativeGrants;
use betterlite_azure::azure_default_chain::provider::{
    ProviderRequest, get_azure_ad_token_provider,
};
use betterlite_azure::azure_hosted_identity::request::HostedIo;
use betterlite_azure::azure_managed_identity::environment::ManagedIdentityEnvironment;
use betterlite_azure::azure_managed_identity::runtime::{FsTokenFiles, ImdsIo};
use betterlite_azure::credentials::source::{CallableTokenProvider, ProviderFailure, TokenReply};
use betterlite_azure::oidc_exchange::AzureOidcExchange;
use betterlite_azure::oidc_exchange::OidcExchangeError;
use betterlite_azure::oidc_exchange::transport::Clock as ExchangeClock;
use betterlite_azure::oidc_exchange::transport::Transport as ExchangeTransport;
use betterlite_config::loader::ConfigError;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::azure_client_secret::Settings as ClientSecretSettings;
use betterlite_config::sections::{azure_default_chain, azure_oidc_exchange};
use betterlite_config::types::ProxyTrust;
use betterlite_env::EnvError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_lookup::ports::{AzureOidcError, AzureOidcTokens};
use secrecy::SecretString;
use tokio::runtime::{Builder, Handle};
use tokio::task::{JoinSet, block_in_place};

use crate::redis_cloud_auth::azure_http::AzureHttp;
use crate::redis_cloud_auth::azure_runtime::{ProductionClock, ProductionHost, ThreadScheduler};

// get_azure_ad_token_provider with the credential type inferred from the environment, as the oidc/azure/<aud> name asks
pub struct ProductionAzureTokens {
    pub environment: BTreeMap<String, String>,
}

// the provider a caller hands the Azure SDK: each call fetches a token for its scope, and a failure is the SDK's ClientAuthenticationError
pub struct EntraTokens {
    pub tokens: ProductionAzureTokens,
    pub scope: String,
}

impl CallableTokenProvider for EntraTokens {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        match self.tokens.blocking_token(&self.scope) {
            Some(token) => Ok(TokenReply::Text(token)),
            None => Err(ProviderFailure {
                class: "ClientAuthenticationError".to_owned(),
                message: "Azure token unavailable".to_owned(),
            }),
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum AzureProviderError {
    #[error(transparent)]
    Environment(#[from] EnvError),
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error(transparent)]
    Redaction(#[from] RedactionError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Exchange(#[from] OidcExchangeError),
    #[error(transparent)]
    Chain(#[from] DefaultChainError),
    #[error(transparent)]
    Runtime(#[from] IoError),
}

// the process's Azure transports, files and parsed settings: everything get_azure_ad_token_provider's grants borrow
struct AzurePieces {
    http: Arc<AzureHttp>,
    clock: Arc<ProductionClock>,
    ids: Arc<RandomIds>,
    files: StdFiles,
    token_files: FsTokenFiles,
    scheduler: ThreadScheduler,
    host: ProductionHost,
    redactor: Redactor,
    managed: ManagedIdentityEnvironment,
    chain: ChainEnvironment,
    exchange: AzureOidcExchange,
    authority_host: Option<String>,
}

impl AzurePieces {
    fn build(
        environment: &BTreeMap<String, String>,
        handle: Handle,
    ) -> Result<Self, AzureProviderError> {
        let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), environment)?);
        let client = ProxiedClient::build(
            base_builder().http1_only(),
            &policy,
            TransportLimits::DEFAULT,
        )?;
        let http = Arc::new(AzureHttp {
            runtime: handle.clone(),
            client,
        });
        let clock = Arc::new(ProductionClock);
        let ids = Arc::new(RandomIds);
        let scheduler = ThreadScheduler { runtime: handle };
        let host = ProductionHost {
            environment: environment.clone(),
        };
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?;
        let managed = ManagedIdentityEnvironment::from_lookup(environment);
        let chain_settings = azure_default_chain::Raw::default().convert(environment)?;
        let chain = ChainEnvironment::from_settings(&chain_settings, environment);
        let exchange = oidc_exchange(environment, &http, &clock)?;
        Ok(Self {
            http,
            clock,
            ids,
            files: StdFiles,
            token_files: FsTokenFiles,
            scheduler,
            host,
            redactor,
            managed,
            chain,
            exchange,
            authority_host: environment.get("AZURE_AUTHORITY_HOST").cloned(),
        })
    }

    fn grants(&self) -> NativeGrants<'_, ProductionHost> {
        NativeGrants {
            transport: Arc::<AzureHttp>::clone(&self.http),
            clock: Arc::<ProductionClock>::clone(&self.clock),
            client_secrets: Mutex::new(ProviderCache::new(
                Arc::<AzureHttp>::clone(&self.http),
                Arc::<ProductionClock>::clone(&self.clock),
                ClientSecretSettings::default(),
            )),
            files: &self.files,
            ids: Arc::<RandomIds>::clone(&self.ids),
            token_files: &self.token_files,
            exchange: &self.exchange,
            managed_environment: &self.managed,
            host: &self.host,
            hosted: HostedIo {
                transport: &*self.http,
                clock: &*self.clock,
                redactor: &self.redactor,
            },
            arc: &*self.http,
            imds: ImdsIo {
                transport: &*self.http,
                scheduler: &self.scheduler,
                ids: &*self.ids,
                clock: &*self.clock,
            },
            password_transport: &*self.http,
            authority_host: self.authority_host.clone(),
        }
    }
}

// the OIDC exchange shares the provider's HTTP client and clock
fn oidc_exchange(
    environment: &BTreeMap<String, String>,
    http: &Arc<AzureHttp>,
    clock: &Arc<ProductionClock>,
) -> Result<AzureOidcExchange, AzureProviderError> {
    let settings = azure_oidc_exchange::Raw::default().convert(environment)?;
    let transport: Arc<dyn ExchangeTransport> = Arc::<AzureHttp>::clone(http);
    let oidc_clock: Arc<dyn ExchangeClock> = Arc::<ProductionClock>::clone(clock);
    Ok(AzureOidcExchange::new(
        settings,
        environment.clone(),
        transport,
        oidc_clock,
    )?)
}

impl ProductionAzureTokens {
    // the sync read the Azure SDK's token providers make; a failure reads as no token
    pub(crate) fn blocking_token(&self, scope: &str) -> Option<SecretString> {
        with_runtime(|handle| self.fetch(handle, scope)).ok()?.ok()
    }

    fn fetch(&self, handle: Handle, scope: &str) -> Result<SecretString, AzureProviderError> {
        let pieces = AzurePieces::build(&self.environment, handle)?;
        let grants = pieces.grants();
        let provider = get_azure_ad_token_provider(&ProviderRequest {
            scope: Some(scope),
            credential: None,
            environment: &pieces.chain,
            grants: &grants,
        })?;
        let token = provider.token()?;
        Ok(token.token)
    }
}

impl AzureOidcTokens for ProductionAzureTokens {
    fn token<'borrowed>(
        &'borrowed self,
        scope: &'borrowed str,
    ) -> SecretFuture<'borrowed, Option<SecretString>, AzureOidcError> {
        let tokens = Self {
            environment: self.environment.clone(),
        };
        let owned_scope = scope.to_owned();
        Box::pin(async move {
            // the grants block on their transports, so the provider runs on the blocking pool over this runtime's handle
            let handle = Handle::current();
            let mut tasks = JoinSet::new();
            tasks.spawn_blocking(move || tokens.fetch(handle, &owned_scope));
            let fetched = match tasks.join_next().await {
                Some(Ok(fetched)) => fetched,
                Some(Err(error)) => {
                    return Err(AzureOidcError::Provider {
                        message: error.to_string(),
                    });
                }
                None => {
                    return Err(AzureOidcError::Provider {
                        message: "the Azure token task did not start".to_owned(),
                    });
                }
            };
            fetched.map(Some).map_err(|error| AzureOidcError::Provider {
                message: error.to_string(),
            })
        })
    }
}

// the SDK transports block, so the sync provider EntraTokens hands the SDK runs off the async threads; without a runtime it gets its own
fn with_runtime<T, W>(work: W) -> Result<T, AzureProviderError>
where
    W: FnOnce(Handle) -> T,
{
    match Handle::try_current() {
        Ok(handle) => Ok(block_in_place(|| work(handle))),
        Err(_outside) => {
            let runtime = Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            Ok(work(runtime.handle().clone()))
        }
    }
}
