use std::collections::BTreeMap;
use std::sync::Arc;

use aws_smithy_async::rt::sleep::{SharedAsyncSleep, TokioSleep};
use aws_smithy_async::time::SharedTimeSource;
use aws_smithy_runtime_api::client::http::SharedHttpClient;
use aws_types::os_shim_internal::Fs;
use betterlite_azure::azure_default_chain::environment::ChainEnvironment;
use betterlite_azure::azure_default_chain::error::DefaultChainError;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::Config;
use betterlite_db::database_refresh_loop::clock::SystemClock;
use betterlite_db::database_refresh_loop::endpoint::WriterEndpoint;
use betterlite_db::database_refresh_loop::minting::DatabaseTokenMinter;
use betterlite_db::database_tokens::provider::{
    AzureProviderCache, AzureProviderFactory, AzureTokenProvider, RdsTokenProvider,
};
use betterlite_db::database_tokens::settings::TokenToggles;
use betterlite_db::database_tokens::strategy::{
    CONFLICTING_TOKEN_AUTH_MESSAGE, DatabaseTokenAuth, DatabaseTokenError, TokenProviders, resolve,
};
use betterlite_db::database_tokens::urls::UrlAssemblyError;
use betterlite_db::rds_credentials::error::RdsCredentialsError;
use betterlite_db::rds_credentials::secrets::EnvironmentSecrets;
use betterlite_db::rds_credentials::{
    RdsCredentialInputs, RdsEndpoint, RdsSources, generate_iam_auth_token,
};
use betterlite_http::aws_duplex::AwsDuplexClient;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::SecretString;
use thiserror::Error;
use tokio::runtime::Handle;

use super::credentials::MintedCredentials;
use crate::redis_cloud_auth::azure_http::{AzureHttp, AzureIo};
use crate::redis_cloud_auth::azure_production::SdkAzureGrants;
use crate::redis_cloud_auth::production::{CloudRedisAuthSetupError, azure_grants};

#[derive(Debug, Error)]
pub enum ProductionTokenError {
    #[error("the proxy policy could not be built")]
    Proxy {
        #[source]
        source: betterlite_env::EnvError,
    },
    #[error("the outbound HTTP client could not be built")]
    Http {
        #[source]
        source: HttpError,
    },
    #[error("the Azure token provider could not be prepared")]
    AzureSetup {
        #[source]
        source: CloudRedisAuthSetupError,
    },
    #[error("the database token strategy could not be resolved")]
    Strategy {
        #[source]
        source: DatabaseTokenError<DefaultChainError>,
    },
}

pub type ProductionUrlError = UrlAssemblyError<DefaultChainError>;

// the filesystem, HTTP client, clock and sleep every RDS mint hands to the AWS credential chain
pub struct AwsSources {
    filesystem: Fs,
    client: SharedHttpClient,
    clock: SharedTimeSource,
    sleep: SharedAsyncSleep,
}

impl AwsSources {
    fn from_proxied(client: &ProxiedClient) -> Self {
        Self {
            filesystem: Fs::real(),
            client: SharedHttpClient::new(AwsDuplexClient::from_proxied(client)),
            clock: SharedTimeSource::default(),
            sleep: SharedAsyncSleep::new(TokioSleep::new()),
        }
    }
}

pub struct SdkRdsTokens {
    pub inputs: RdsCredentialInputs,
    pub environment: BTreeMap<String, String>,
    pub runtime: Handle,
    pub sources: Option<AwsSources>,
}

// no signer is kept, so every mint loads fresh credentials from a role or a web identity token
impl RdsTokenProvider for SdkRdsTokens {
    fn mint(&self, endpoint: &RdsEndpoint<'_>) -> Result<SecretString, RdsCredentialsError> {
        let Some(aws) = &self.sources else {
            return Err(RdsCredentialsError::NoCredentials);
        };
        let lookup = SecretLookup::environment_only();
        let secrets = EnvironmentSecrets {
            lookup: &lookup,
            environment: &self.environment,
        };
        let sources = RdsSources {
            secrets: &secrets,
            environment: &self.environment,
            filesystem: aws.filesystem.clone(),
            client: aws.client.clone(),
            clock: aws.clock.clone(),
            sleep: aws.sleep.clone(),
        };
        self.runtime.block_on(generate_iam_auth_token(
            endpoint,
            None,
            &self.inputs,
            sources,
        ))
    }
}

pub struct SdkAzureTokens<H: AzureIo> {
    pub grants: Option<Arc<SdkAzureGrants<H>>>,
    pub environment: ChainEnvironment,
}

pub struct SdkAzureTokenProvider<H: AzureIo> {
    grants: Arc<SdkAzureGrants<H>>,
    environment: ChainEnvironment,
    scope: String,
}

impl<H: AzureIo> AzureTokenProvider for SdkAzureTokenProvider<H> {
    type Error = DefaultChainError;

    fn token(&self) -> Result<SecretString, Self::Error> {
        self.grants
            .with_provider(&self.environment, &self.scope, None, |provider| {
                provider.token()
            })
            .map(|chain| chain.token)
    }
}

impl<H: AzureIo> AzureProviderFactory for SdkAzureTokens<H> {
    type Provider = SdkAzureTokenProvider<H>;
    type Error = DefaultChainError;

    fn build(&self, scope: &str) -> Result<Arc<Self::Provider>, Self::Error> {
        let Some(grants) = &self.grants else {
            return Err(DefaultChainError::Construction {
                message: "the Azure token provider is not configured".to_owned(),
            });
        };
        grants.with_provider(&self.environment, scope, None, |_provider| Ok(()))?;
        Ok(Arc::new(SdkAzureTokenProvider {
            grants: Arc::clone(grants),
            environment: self.environment.clone(),
            scope: scope.to_owned(),
        }))
    }
}

pub fn production_token_providers(
    config: &Config,
    environment: &BTreeMap<String, String>,
    runtime: Handle,
) -> Result<TokenProviders<SdkAzureTokens<AzureHttp>>, ProductionTokenError> {
    let toggles = config.sections.database_tokens.toggles;
    reject_conflicting_toggles(toggles)?;
    let client = production_client(config, environment, toggles)?;
    let azure = azure_tokens(config, environment, client.as_ref(), &runtime)?;
    let sources = client
        .as_ref()
        .filter(|_| toggles.iam_token_db_auth)
        .map(AwsSources::from_proxied);
    let rds = Arc::new(SdkRdsTokens {
        inputs: config.sections.rds_credentials.credentials.clone(),
        environment: environment.clone(),
        runtime,
        sources,
    });
    Ok(TokenProviders {
        rds,
        azure: Arc::new(AzureProviderCache::new(azure)),
    })
}

pub fn production_credentials(
    config: &Config,
    environment: &BTreeMap<String, String>,
    runtime: Handle,
) -> Result<MintedCredentials<DatabaseTokenMinter<SdkAzureTokens<AzureHttp>>>, ProductionTokenError>
{
    let providers = production_token_providers(config, environment, runtime)?;
    let auth = resolve(config.sections.database_tokens.toggles, &providers)
        .map_err(|source| ProductionTokenError::Strategy { source })?;
    let reader_token_auth = auth.as_ref().map(DatabaseTokenAuth::kind);
    let pooled = config.sections.database_tokens.pooled_database_url;
    let writer_token_auth = reader_token_auth.filter(|_| !pooled);
    Ok(MintedCredentials {
        minter: Arc::new(DatabaseTokenMinter { auth }),
        writer_token_auth,
        reader_token_auth,
        writer_endpoint: writer_endpoint(config),
        clock: Arc::new(SystemClock),
    })
}

fn writer_endpoint(config: &Config) -> WriterEndpoint {
    let endpoints = &config.sections.database_urls.endpoints;
    WriterEndpoint {
        host: endpoints.database_host.clone(),
        port: endpoints.database_port.clone(),
        user: endpoints.database_user.clone(),
        name: endpoints.database_name.clone(),
        schema: endpoints.database_schema.clone(),
    }
}

fn azure_tokens(
    config: &Config,
    environment: &BTreeMap<String, String>,
    client: Option<&ProxiedClient>,
    runtime: &Handle,
) -> Result<Arc<SdkAzureTokens<AzureHttp>>, ProductionTokenError> {
    let grants = match client.filter(|_| {
        config
            .sections
            .database_tokens
            .toggles
            .azure_postgresql_auth
    }) {
        Some(http) => Some(
            azure_grants(config, environment, http, runtime)
                .map_err(|source| ProductionTokenError::AzureSetup { source })?,
        ),
        None => None,
    };
    Ok(Arc::new(SdkAzureTokens {
        grants,
        environment: ChainEnvironment::from_settings(
            &config.sections.azure_default_chain,
            environment,
        ),
    }))
}

const fn reject_conflicting_toggles(toggles: TokenToggles) -> Result<(), ProductionTokenError> {
    if toggles.iam_token_db_auth && toggles.azure_postgresql_auth {
        return Err(ProductionTokenError::Strategy {
            source: DatabaseTokenError::Conflict {
                message: CONFLICTING_TOKEN_AUTH_MESSAGE,
            },
        });
    }
    Ok(())
}

fn production_client(
    config: &Config,
    environment: &BTreeMap<String, String>,
    toggles: TokenToggles,
) -> Result<Option<ProxiedClient>, ProductionTokenError> {
    if !(toggles.iam_token_db_auth || toggles.azure_postgresql_auth) {
        return Ok(None);
    }
    let proxy = Arc::new(
        ProxyPolicy::resolve(&config.litellm_settings.proxy_trust, environment)
            .map_err(|source| ProductionTokenError::Proxy { source })?,
    );
    ProxiedClient::outbound(&proxy)
        .map(Some)
        .map_err(|source| ProductionTokenError::Http { source })
}
