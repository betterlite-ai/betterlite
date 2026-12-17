use std::collections::BTreeMap;
use std::sync::Arc;

use aws_config::BehaviorVersion;
use betterlite_azure::azure_default_chain::environment::ChainEnvironment;
use betterlite_azure::azure_default_chain::error::DefaultChainError;
use betterlite_azure::azure_default_chain::provider::{
    ProviderRequest, get_azure_ad_token_provider,
};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::Config;
use betterlite_db::database_refresh_loop::clock::SystemClock;
use betterlite_db::database_refresh_loop::endpoint::WriterEndpoint;
use betterlite_db::database_refresh_loop::minting::DatabaseTokenMinter;
use betterlite_db::database_tokens::provider::{
    AzureProviderFactory, AzureTokenProvider, RdsTokenProvider,
};
use betterlite_db::database_tokens::settings::TokenToggles;
use betterlite_db::database_tokens::strategy::{
    CONFLICTING_TOKEN_AUTH_MESSAGE, DatabaseTokenError, TokenProviders, resolve,
};
use betterlite_db::rds_credentials::secrets::EnvironmentSecrets;
use betterlite_db::rds_credentials::{RdsCredentialInputs, RdsEndpoint, RdsSources};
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

pub struct SdkRdsTokens {
    pub inputs: RdsCredentialInputs,
    pub environment: BTreeMap<String, String>,
    pub runtime: Handle,
}

impl RdsTokenProvider for SdkRdsTokens {
    fn mint(
        &self,
        endpoint: &RdsEndpoint<'_>,
    ) -> Result<SecretString, betterlite_db::rds_credentials::error::RdsCredentialsError> {
        self.runtime.block_on(async {
            let sdk = aws_config::defaults(BehaviorVersion::latest()).load().await;
            let Some(client) = sdk.http_client() else {
                return Err(
                    betterlite_db::rds_credentials::error::RdsCredentialsError::NoCredentials,
                );
            };
            let Some(clock) = sdk.time_source() else {
                return Err(
                    betterlite_db::rds_credentials::error::RdsCredentialsError::NoCredentials,
                );
            };
            let Some(sleep) = sdk.sleep_impl() else {
                return Err(
                    betterlite_db::rds_credentials::error::RdsCredentialsError::NoCredentials,
                );
            };
            let lookup = SecretLookup::environment_only();
            let secrets = EnvironmentSecrets {
                lookup: &lookup,
                environment: &self.environment,
            };
            let sources = RdsSources {
                secrets: &secrets,
                environment: &self.environment,
                filesystem: Default::default(),
                client,
                clock,
                sleep,
            };
            betterlite_db::rds_credentials::generate_iam_auth_token(
                endpoint,
                None,
                &self.inputs,
                sources,
            )
            .await
        })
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
        let request = ProviderRequest {
            scope: Some(&self.scope),
            credential: None,
            environment: &self.environment,
            grants: self.grants.as_ref(),
        };
        let provider = get_azure_ad_token_provider(&request)?;
        Ok(provider.token()?.token)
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
        let request = ProviderRequest {
            scope: Some(scope),
            credential: None,
            environment: &self.environment,
            grants: grants.as_ref(),
        };
        let _validated = get_azure_ad_token_provider(&request)?;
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
    let grants = production_azure_grants(config, environment, runtime, toggles)?;
    let azure = Arc::new(SdkAzureTokens {
        grants,
        environment: ChainEnvironment::from_settings(
            &config.sections.azure_default_chain,
            environment,
        ),
    });
    let rds = Arc::new(SdkRdsTokens {
        inputs: config.sections.rds_credentials.credentials.clone(),
        environment: environment.clone(),
        runtime,
    });
    Ok(TokenProviders {
        rds,
        azure: Arc::new(betterlite_db::database_tokens::provider::AzureProviderCache::new(azure)),
    })
}

pub fn production_credentials(
    config: &Config,
    environment: &BTreeMap<String, String>,
    runtime: Handle,
) -> Result<MintedCredentials<DatabaseTokenMinter<SdkAzureTokens<AzureHttp>>>, ProductionTokenError>
{
    production_token_providers(config, environment, runtime).and_then(|providers| {
        let auth = resolve(config.sections.database_tokens.toggles, &providers)
            .map_err(|source| ProductionTokenError::Strategy { source })?;
        let writer_token_auth = if config.sections.database_tokens.pooled_database_url {
            None
        } else {
            auth.as_ref().map(|auth| auth.kind())
        };
        let reader_token_auth = auth.as_ref().map(|auth| auth.kind());
        let endpoints = &config.sections.database_urls.endpoints;
        Ok(MintedCredentials {
            minter: Arc::new(DatabaseTokenMinter { auth }),
            writer_token_auth,
            reader_token_auth,
            writer_endpoint: WriterEndpoint {
                host: endpoints.database_host.clone(),
                port: endpoints.database_port.clone(),
                user: endpoints.database_user.clone(),
                name: endpoints.database_name.clone(),
                schema: endpoints.database_schema.clone(),
            },
            clock: Arc::new(SystemClock),
        })
    })
}

fn reject_conflicting_toggles(toggles: TokenToggles) -> Result<(), ProductionTokenError> {
    if toggles.iam_token_db_auth && toggles.azure_postgresql_auth {
        return Err(ProductionTokenError::Strategy {
            source: DatabaseTokenError::Conflict {
                message: CONFLICTING_TOKEN_AUTH_MESSAGE,
            },
        });
    }
    Ok(())
}

fn production_azure_grants(
    config: &Config,
    environment: &BTreeMap<String, String>,
    runtime: Handle,
    toggles: TokenToggles,
) -> Result<Option<Arc<SdkAzureGrants<AzureHttp>>>, ProductionTokenError> {
    if !toggles.azure_postgresql_auth {
        return Ok(None);
    }
    let proxy = Arc::new(
        ProxyPolicy::resolve(&config.litellm_settings.proxy_trust, environment)
            .map_err(|source| ProductionTokenError::Proxy { source })?,
    );
    let http =
        ProxiedClient::outbound(&proxy).map_err(|source| ProductionTokenError::Http { source })?;
    let grants = azure_grants(config, environment, &http, &runtime)
        .map_err(|source| ProductionTokenError::AzureSetup { source })?;
    Ok(Some(grants))
}
