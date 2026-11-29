mod logging;
mod polly;
pub mod secret_manager;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_credential_types::provider::SharedCredentialsProvider;
use aws_smithy_async::rt::sleep::{SharedAsyncSleep, TokioSleep};
use aws_smithy_async::time::SharedTimeSource;
use aws_smithy_runtime_api::client::http::SharedHttpClient;
use aws_types::os_shim_internal::Fs;
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::bedrock_web_identity;
use betterlite_config::tls::{Verification, VerifySetting};
use betterlite_context::local_ttl_cache::CacheError as LocalCacheError;
use betterlite_context::local_ttl_cache::LocalTtlCache;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_http::aws_duplex::AwsDuplexClient;
use betterlite_http::proxy::ProxiedClient;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;

use self::secret_manager::SdkDefaultChain;
use super::AwsCredentialResolver;
use super::CredentialSource;
use super::error::CredentialError;
use crate::aws_endpoints::sts::{StsClientKwargs, StsSettings, sts_client_kwargs};
use crate::aws_settings::credential_cache::CacheError as CredentialCacheError;
use crate::aws_settings::credential_cache::CredentialCache;
use crate::aws_settings::sources::Credentials;
use betterlite_http::aws_sources::NativeSources;

// litellm/constants.py's BEDROCK_IAM_CACHE_MAX_ENTRIES, and InMemoryCache's item size
const CACHE_CAPACITY: i64 = 1000;
const CACHE_ITEM_KIB: i64 = 1024;
// betterlite-python's MCP signer gives the SDK chain the same bound
const CREDENTIALS_TIMEOUT_SECONDS: u64 = 60;

#[derive(Clone)]
pub struct AwsCredentialChain {
    pub cache: Arc<CredentialCache>,
    pub native: Arc<NativeSources>,
    pub secrets: Arc<SecretLookup>,
    pub max_policy_size: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum ChainError {
    #[error("BEDROCK_MAX_POLICY_SIZE cannot be read")]
    Section(#[from] ConfigError),
    #[error("the credential cache limits cannot be built")]
    LocalCache(#[source] LocalCacheError),
    #[error("the credential redactor cannot be built")]
    Redactor(#[source] RedactionError),
    #[error("the AWS credential cache cannot be built")]
    CredentialCache(#[source] CredentialCacheError),
}

impl AwsCredentialChain {
    pub fn from_environment(
        environment: BTreeMap<String, String>,
        client: &ProxiedClient,
        secrets: Arc<SecretLookup>,
    ) -> Result<Self, ChainError> {
        let policy = bedrock_web_identity::Raw::default()
            .convert(&environment)
            .map_err(ChainError::Section)?;
        let native = Arc::new(NativeSources {
            environment,
            filesystem: Fs::real(),
            client: SharedHttpClient::new(AwsDuplexClient::from_proxied(client)),
            clock: SharedTimeSource::default(),
            sleep: SharedAsyncSleep::new(TokioSleep::new()),
            timeout: Duration::from_secs(CREDENTIALS_TIMEOUT_SECONDS),
        });
        let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
        });
        let memory =
            LocalTtlCache::with_clock(Some(CACHE_CAPACITY), None, None, CACHE_ITEM_KIB, clock)
                .map_err(ChainError::LocalCache)?;
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(ChainError::Redactor)?;
        let cache = CredentialCache::new(DualLocalCache {
            memory: Arc::new(Mutex::new(memory)),
            default_in_memory_ttl: None,
            diagnostics: Diagnostics {
                redactor: Arc::new(redactor),
                emit: Arc::new(|_event| {}),
            },
        })
        .map_err(ChainError::CredentialCache)?;
        Ok(Self {
            cache: Arc::new(cache),
            native,
            secrets,
            max_policy_size: policy.max_policy_size,
        })
    }

    // load_aws_kms builds a boto3 KMS client at AWS_REGION_NAME with the default chain, never LiteLLM's role settings
    #[must_use]
    pub fn kms_credentials(&self) -> SharedCredentialsProvider {
        SharedCredentialsProvider::new(SdkDefaultChain {
            native: Arc::clone(&self.native),
            region: self.native.environment.get("AWS_REGION_NAME").cloned(),
        })
    }

    pub async fn get_credentials(
        &self,
        settings: &AwsSettings,
        ssl_verify: Option<&VerifySetting>,
    ) -> Result<Credentials, CredentialError> {
        let effective = settings.clone().with_environment(&self.native.environment);
        let sts = self.sts_kwargs(&effective, None)?;
        AwsCredentialResolver {
            cache: &self.cache,
            native: &self.native,
            secrets: &self.secrets,
            sts: &sts,
            max_policy_size: self.max_policy_size,
        }
        .get_credentials(&effective, ssl_verify)
        .await
    }

    // LiteLLM's resolve_credentials hands its aws_region_name argument to get_credentials, which fills every unset parameter from the AWS_* environment names
    pub async fn resolve_credentials_with_region(
        &self,
        auth_params: &AwsSettings,
        region: Option<&str>,
    ) -> Result<Credentials, CredentialError> {
        let call_region = region.map(str::to_owned);
        let mut requested = auth_params.clone();
        requested.region_name = call_region;
        self.get_credentials(&requested, None).await
    }

    // _build_sts_client_kwargs and _resolve_sts_region, built again for every call
    fn sts_kwargs(
        &self,
        settings: &AwsSettings,
        region: Option<&str>,
    ) -> Result<StsClientKwargs, CredentialError> {
        sts_client_kwargs(
            &StsSettings {
                endpoint: settings.sts_endpoint.as_deref(),
                aws_region: self
                    .native
                    .environment
                    .get("AWS_REGION")
                    .map(String::as_str),
                aws_default_region: self
                    .native
                    .environment
                    .get("AWS_DEFAULT_REGION")
                    .map(String::as_str),
                configured_region: region.or(settings.region_name.as_deref()),
            },
            Verification::Enabled,
        )
        .map_err(CredentialError::StsEndpoint)
    }
}

impl CredentialSource for AwsCredentialChain {
    async fn resolve(
        &self,
        settings: AwsSettings,
        region: String,
    ) -> Result<Credentials, CredentialError> {
        self.resolve_credentials_with_region(&settings, Some(&region))
            .await
    }
}
