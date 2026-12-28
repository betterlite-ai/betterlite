use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_azure::azure_certificate::assertion::RandomIds;
use betterlite_azure::azure_certificate::credential::StdFiles;
use betterlite_azure::azure_default_chain::environment::ChainEnvironment;
use betterlite_azure::azure_managed_identity::environment::ManagedIdentityEnvironment;
use betterlite_azure::azure_managed_identity::runtime::FsTokenFiles;
use betterlite_azure::oidc_exchange::transport::{Clock as OidcClock, Transport as OidcTransport};
use betterlite_azure::oidc_exchange::{AzureOidcExchange, OidcExchangeError};
use betterlite_config::loader::{ConfigError, EnvironmentLookup as ConfigLookup};
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup as _;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::secret_reads::{ReadProbe, read_through_manager};
use betterlite_redis::redis_live_client::credentials::RedisCredentialSource;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_vertex::credential_sources::files::StdFiles as VertexFiles;
use betterlite_vertex::credential_sources::sdk::{GoogleAuth, HttpPolicy};
use thiserror::Error;
use tokio::runtime::Handle;

use super::aws::load_default_provider;
use super::azure_http::AzureHttp;
use super::azure_production::{KeptProvider, SdkAzureGrants, TokenCache};
use super::azure_runtime::{ProductionClock, ProductionHost, ThreadScheduler};
use super::gcp_production::VertexAdcTokenSource;
use super::{CloudRedisAuthDeps, cloud_redis_auth};

#[derive(Debug, Error)]
pub enum CloudRedisAuthSetupError {
    #[error("the Azure OIDC exchange could not be built: {source}")]
    OidcExchange {
        #[source]
        source: OidcExchangeError,
    },
    #[error("the Azure secret redactor could not be built: {source}")]
    Redactor {
        #[source]
        source: RedactionError,
    },
    #[error("the AWS default credential chain resolved no provider")]
    AwsCredentialsMissing,
    #[error(transparent)]
    Settings(#[from] RedisSettingsError),
    #[error(transparent)]
    Credentials(#[from] ConfigError),
}

// betterlite-config's lookup over the replay probe, so resolve_with sees the names the manager answered
struct ProbeLookup<'probe, 'reads>(&'probe ReadProbe<'reads>);

impl ConfigLookup for ProbeLookup<'_, '_> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.0.lookup(name)
    }
}

// _get_redis_client_logic picks GCP, Azure AD or ElastiCache IAM from names it reads through get_secret, so the choice replays over the manager
pub async fn production_cloud_redis_auth(
    config: &Config,
    environment: &BTreeMap<String, String>,
    secrets: &LiveSecrets,
    http: ProxiedClient,
) -> Result<Option<Arc<dyn RedisCredentialSource>>, CloudRedisAuthSetupError> {
    let section = &config.sections.redis_credentials;
    let (_copy, resolved) =
        read_through_manager(secrets, |probe| section.resolve_with(&ProbeLookup(probe))).await?;
    let credentials = resolved?;
    if credentials.provider.is_none() {
        return Ok(None);
    }
    let runtime = Handle::current();
    let azure = azure_grants(config, environment, &http, &runtime)?;
    let aws = load_default_provider()
        .await
        .ok_or(CloudRedisAuthSetupError::AwsCredentialsMissing)?;
    let deps = CloudRedisAuthDeps {
        adc: Arc::new(VertexAdcTokenSource {
            runtime: runtime.clone(),
            environment: config.sections.vertex_credential_sources.adc.clone(),
            files: VertexFiles,
            http: GoogleAuth {
                client: http.clone(),
                policy: HttpPolicy::default(),
            },
        }),
        runtime,
        http,
        azure,
        aws,
    };
    Ok(cloud_redis_auth(&credentials, &deps))
}

pub(crate) fn azure_grants(
    config: &Config,
    environment: &BTreeMap<String, String>,
    http: &ProxiedClient,
    runtime: &Handle,
) -> Result<Arc<SdkAzureGrants<AzureHttp>>, CloudRedisAuthSetupError> {
    let azure_http = Arc::new(AzureHttp {
        runtime: runtime.clone(),
        client: http.clone(),
    });
    let clock = Arc::new(ProductionClock);
    let (exchange, redactor) = exchange_and_redactor(config, environment, &azure_http, &clock)?;
    Ok(Arc::new(SdkAzureGrants::<AzureHttp> {
        http: azure_http,
        clock,
        files: StdFiles,
        ids: Arc::new(RandomIds),
        token_files: FsTokenFiles,
        scheduler: Box::new(ThreadScheduler {
            runtime: runtime.clone(),
        }),
        host: ProductionHost {
            environment: environment.clone(),
        },
        redactor,
        environment: ManagedIdentityEnvironment::from_lookup(environment),
        chain_environment: ChainEnvironment::from_settings(
            &config.sections.azure_default_chain,
            environment,
        ),
        exchange,
        authority_host: environment.get("AZURE_AUTHORITY_HOST").cloned(),
        client_secret_settings: config.sections.azure_client_secret.clone(),
        client_secrets: KeptProvider::default(),
        managed_identity_tokens: TokenCache::default(),
        default_tokens: TokenCache::default(),
    }))
}

fn exchange_and_redactor(
    config: &Config,
    environment: &BTreeMap<String, String>,
    http: &Arc<AzureHttp>,
    clock: &Arc<ProductionClock>,
) -> Result<(AzureOidcExchange, Redactor), CloudRedisAuthSetupError> {
    let transport: Arc<dyn OidcTransport> = Arc::<AzureHttp>::clone(http);
    let oidc_clock: Arc<dyn OidcClock> = Arc::<ProductionClock>::clone(clock);
    let exchange = AzureOidcExchange::new(
        config.sections.azure_oidc_exchange.clone(),
        environment.clone(),
        transport,
        oidc_clock,
    )
    .map_err(|source| CloudRedisAuthSetupError::OidcExchange { source })?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|source| CloudRedisAuthSetupError::Redactor { source })?;
    Ok((exchange, redactor))
}
