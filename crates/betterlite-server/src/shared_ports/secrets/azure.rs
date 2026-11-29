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
use betterlite_secret_managers::secret_lookup::ports::{AzureOidcError, AzureOidcTokens};
use secrecy::SecretString;
use tokio::runtime::{Builder, Handle};
use tokio::task::block_in_place;

use crate::redis_cloud_auth::azure_http::AzureHttp;
use crate::redis_cloud_auth::azure_runtime::{ProductionClock, ProductionHost, ThreadScheduler};

// get_azure_ad_token_provider with the credential type inferred from the environment, as the oidc/azure/<aud> name asks
pub struct ProductionAzureTokens {
    pub environment: BTreeMap<String, String>,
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

impl ProductionAzureTokens {
    fn fetch(&self, handle: Handle, scope: &str) -> Result<SecretString, AzureProviderError> {
        let environment = &self.environment;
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
        let files = StdFiles;
        let ids = Arc::new(RandomIds);
        let token_files = FsTokenFiles;
        let scheduler = ThreadScheduler { runtime: handle };
        let host = ProductionHost {
            environment: environment.clone(),
        };
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?;
        let managed = ManagedIdentityEnvironment::from_lookup(environment);
        let chain_settings = azure_default_chain::Raw::default().convert(environment)?;
        let chain = ChainEnvironment::from_settings(&chain_settings, environment);
        let exchange_settings = azure_oidc_exchange::Raw::default().convert(environment)?;
        let transport: Arc<dyn ExchangeTransport> = Arc::<AzureHttp>::clone(&http);
        let oidc_clock: Arc<dyn ExchangeClock> = Arc::<ProductionClock>::clone(&clock);
        let exchange = AzureOidcExchange::new(
            exchange_settings,
            environment.clone(),
            transport,
            oidc_clock,
        )?;
        let grants = NativeGrants {
            transport: Arc::<AzureHttp>::clone(&http),
            clock: Arc::<ProductionClock>::clone(&clock),
            client_secrets: Mutex::new(ProviderCache::new(
                Arc::<AzureHttp>::clone(&http),
                Arc::<ProductionClock>::clone(&clock),
                ClientSecretSettings::default(),
            )),
            files: &files,
            ids: Arc::<RandomIds>::clone(&ids),
            token_files: &token_files,
            exchange: &exchange,
            managed_environment: &managed,
            host: &host,
            hosted: HostedIo {
                transport: &*http,
                clock: &*clock,
                redactor: &redactor,
            },
            arc: &*http,
            imds: ImdsIo {
                transport: &*http,
                scheduler: &scheduler,
                ids: &*ids,
                clock: &*clock,
            },
            password_transport: &*http,
            authority_host: environment.get("AZURE_AUTHORITY_HOST").cloned(),
        };
        let provider = get_azure_ad_token_provider(&ProviderRequest {
            scope: Some(scope),
            credential: None,
            environment: &chain,
            grants: &grants,
        })?;
        let token = provider.token()?;
        Ok(token.token)
    }
}

impl AzureOidcTokens for ProductionAzureTokens {
    fn token(&self, scope: &str) -> Result<Option<SecretString>, AzureOidcError> {
        let fetched = with_runtime(|handle| self.fetch(handle, scope));
        let token = match fetched {
            Ok(Ok(token)) => token,
            Ok(Err(error)) | Err(error) => {
                return Err(AzureOidcError::Provider {
                    message: format!("{error}"),
                });
            }
        };
        Ok(Some(token))
    }
}

// the SDK transports block, so the whole provider runs off the async threads; without a runtime it gets its own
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
