use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use aws_config::retry::RetryConfig;
use aws_credential_types::Credentials as SdkCredentials;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::future;
use aws_types::region::Region;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::types::ProxyTrust;
use betterlite_context::aws_partition::get_aws_partition;
use betterlite_env::EnvError;
use betterlite_http::aws_sources::NativeSources;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_secret_managers::aws::AwsDependencies;
use betterlite_secret_managers::aws::AwsSecretsManager;
use betterlite_secret_managers::aws::client_init::{
    AwsKeyManagementSettings, AwsSecretManagerRuntime, load_aws_secret_manager,
};
use betterlite_secret_managers::aws::request_signing::{
    AwsCredentialsInfo, AwsOptionalParams, CredentialResolver,
};
use betterlite_secret_managers::aws_kms::initialization::build_client as build_aws_kms_client;
use betterlite_secret_managers::aws_kms::{AwsKmsError, KmsClient};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_read_dispatch::aws_http::AwsHttpTransport;
use betterlite_secret_managers::secret_read_dispatch::reqwest_exchange::ReqwestExchange;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use thiserror::Error;

use super::AwsCredentialChain;
use super::ChainError;
use crate::aws_endpoints::error::AwsEndpointError;
use crate::aws_endpoints::region::{LlmRegion, llm_region_name};
use crate::credentials::error::CredentialError;

// LiteLLM's KMS client keeps botocore's 60 second operation timeout
const KMS_OPERATION_TIMEOUT_SECONDS: u64 = 60;

#[derive(Debug, Error)]
pub enum SecretManagerCredentialError {
    #[error(transparent)]
    Region(#[from] AwsEndpointError),
    #[error("the AWS credential lookup failed")]
    Credentials(#[source] CredentialError),
}

#[derive(Debug, Error)]
pub enum SecretManagerBootError {
    #[error("the proxy policy cannot be built")]
    Proxy(#[source] EnvError),
    #[error("the proxied HTTP client cannot be built")]
    Client(#[source] HttpError),
    #[error("the AWS credential chain cannot be built")]
    Chain(#[source] ChainError),
    #[error("the AWS KMS credentials cannot be built")]
    Kms(#[source] AwsKmsError),
    #[error("the AWS Secrets Manager client was not installed")]
    NotInstalled,
}

// _get_boto_credentials_from_optional_params: region from the params or the AWS_* names, the auth params popped into one AwsSettings
#[async_trait]
impl CredentialResolver for AwsCredentialChain {
    type Error = SecretManagerCredentialError;

    async fn resolve_credentials(
        &self,
        optional_params: &mut AwsOptionalParams,
    ) -> Result<AwsCredentialsInfo, Self::Error> {
        let explicit_region = optional_params.aws_region_name.take();
        let region = secret_manager_region(self, explicit_region.as_deref())
            .map_err(SecretManagerCredentialError::Region)?;
        let settings = AwsSettings {
            access_key_id: optional_params.aws_access_key_id.take(),
            secret_access_key: optional_params.aws_secret_access_key.take(),
            session_token: optional_params.aws_session_token.take(),
            region_name: Some(region.clone()),
            session_name: optional_params.aws_session_name.take(),
            profile_name: optional_params.aws_profile_name.take(),
            role_name: optional_params.aws_role_name.take(),
            web_identity_token: optional_params.aws_web_identity_token.take(),
            sts_endpoint: optional_params.aws_sts_endpoint.take(),
            external_id: optional_params.aws_external_id.take(),
            session_tags: None,
            role_arn: None,
            web_identity_token_file: None,
            bearer_token: None,
        };
        let runtime_endpoint = optional_params.aws_bedrock_runtime_endpoint.take();
        let credentials = AwsCredentialChain::resolve_credentials(self, &settings, Some(&region))
            .await
            .map_err(SecretManagerCredentialError::Credentials)?;
        Ok(AwsCredentialsInfo {
            aws_region_name: region,
            aws_bedrock_runtime_endpoint: runtime_endpoint,
            credentials,
        })
    }
}

// _resolve_sts_region's order for a Secrets Manager call: the explicit param, then the three AWS_* names
fn secret_manager_region(
    chain: &AwsCredentialChain,
    explicit: Option<&str>,
) -> Result<String, AwsEndpointError> {
    let environment = &chain.native.environment;
    llm_region_name(LlmRegion {
        explicit,
        model: None,
        model_id: None,
        environment_region_name: environment.get("AWS_REGION_NAME").map(String::as_str),
        environment_region: environment.get("AWS_REGION").map(String::as_str),
        session_region: environment.get("AWS_DEFAULT_REGION").map(String::as_str),
    })
}

// boto3's KMS client resolves its region from AWS_REGION_NAME alone and its credentials from the SDK default chain
pub(super) struct SdkDefaultChain {
    pub(super) native: Arc<NativeSources>,
    pub(super) region: Option<String>,
}

impl fmt::Debug for SdkDefaultChain {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SdkDefaultChain")
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

impl SdkDefaultChain {
    async fn load(&self) -> Result<SdkCredentials, CredentialsError> {
        let environment = HashMap::from_iter(self.native.environment.clone());
        let base = self
            .native
            .sdk_loader(environment)
            .retry_config(RetryConfig::disabled());
        let loader = match self.region.as_deref() {
            Some(region) => base.region(Region::new(region.to_owned())),
            None => base,
        };
        let config = loader.load().await;
        let provider = config
            .credentials_provider()
            .ok_or_else(CredentialsError::not_loaded_no_source)?;
        provider.provide_credentials().await
    }
}

impl ProvideCredentials for SdkDefaultChain {
    fn provide_credentials<'source>(&'source self) -> future::ProvideCredentials<'source>
    where
        Self: 'source,
    {
        future::ProvideCredentials::new(self.load())
    }
}

struct AwsSecretManagerSlot(Option<AwsSecretsManager<AwsCredentialChain, AwsHttpTransport>>);

impl AwsSecretManagerRuntime<AwsCredentialChain, AwsHttpTransport> for AwsSecretManagerSlot {
    type Error = SecretManagerBootError;

    fn set_secret_manager_client(
        &mut self,
        client: AwsSecretsManager<AwsCredentialChain, AwsHttpTransport>,
    ) -> Result<(), SecretManagerBootError> {
        self.0 = Some(client);
        Ok(())
    }

    fn set_key_management_system(
        &mut self,
        _system: KeyManagementSystem,
    ) -> Result<(), SecretManagerBootError> {
        Ok(())
    }
}

// The secret manager's chain is its own: the server's shared chain does not exist yet when it loads
fn boot_chain(
    environment: &BTreeMap<String, String>,
) -> Result<AwsCredentialChain, SecretManagerBootError> {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), environment)
        .map_err(SecretManagerBootError::Proxy)?;
    let client =
        ProxiedClient::outbound(&Arc::new(policy)).map_err(SecretManagerBootError::Client)?;
    AwsCredentialChain::from_environment(
        environment.clone(),
        &client,
        Arc::new(SecretLookup::environment_only()),
    )
    .map_err(SecretManagerBootError::Chain)
}

pub fn secret_manager_client(
    environment: &BTreeMap<String, String>,
    settings: &AwsKeyManagementSettings,
) -> Result<AwsSecretsManager<AwsCredentialChain, AwsHttpTransport>, SecretManagerBootError> {
    let mut slot = AwsSecretManagerSlot(None);
    let dependencies = AwsDependencies {
        environment: environment.clone(),
        transport: Arc::new(AwsHttpTransport {
            exchange: Arc::new(ReqwestExchange::default()),
        }),
        resolver: boot_chain(environment)?,
        dns_suffix: |region| get_aws_partition(Some(region)).dns_suffix,
        clock: SystemTime::now,
    };
    load_aws_secret_manager(true, settings, dependencies, &mut slot)?;
    slot.0.ok_or(SecretManagerBootError::NotInstalled)
}

pub fn kms_client(
    environment: &BTreeMap<String, String>,
) -> Result<KmsClient, SecretManagerBootError> {
    let chain = boot_chain(environment)?;
    let client = build_aws_kms_client(
        environment,
        chain.native.client.clone(),
        Some(chain.kms_credentials()),
        Duration::from_secs(KMS_OPERATION_TIMEOUT_SECONDS),
    )
    .map_err(SecretManagerBootError::Kms)?;
    Ok(KmsClient { client })
}
