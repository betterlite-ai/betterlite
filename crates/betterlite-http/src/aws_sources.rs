use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::time::Duration;

use aws_config::{BehaviorVersion, ConfigLoader, retry::RetryConfig, timeout::TimeoutConfig};
use aws_credential_types::provider::{ProvideCredentials as _, error::CredentialsError};
use aws_smithy_async::{rt::sleep::SharedAsyncSleep, time::SharedTimeSource};
use aws_smithy_runtime_api::client::http::SharedHttpClient;
use aws_types::{
    os_shim_internal::{Env, Fs},
    region::Region,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_sigv4::credentials::Credentials;
use secrecy::SecretString;

#[derive(thiserror::Error)]
pub enum SourceError {
    #[error("AWS credential source failed")]
    Provider(#[source] CredentialsError),
    #[error("AWS credential provider is unavailable")]
    MissingProvider,
}

impl fmt::Debug for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// the filesystem, HTTP client, clock and sleep both the SDK chain and the MCP signer read
pub struct NativeSources {
    pub environment: BTreeMap<String, String>,
    pub filesystem: Fs,
    pub client: SharedHttpClient,
    pub clock: SharedTimeSource,
    pub sleep: SharedAsyncSleep,
    pub timeout: Duration,
}

impl NativeSources {
    // the MCP signer passes its whole map and keeps the SDK's default retries; Bedrock's loader below disables them
    #[must_use]
    pub fn sdk_loader(&self, environment: HashMap<String, String>) -> ConfigLoader {
        aws_config::defaults(BehaviorVersion::latest())
            .env(Env::from(environment))
            .fs(self.filesystem.clone())
            .http_client(self.client.clone())
            .time_source(self.clock.clone())
            .sleep_impl(self.sleep.clone())
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(self.timeout)
                    .build(),
            )
    }

    fn loader(&self, settings: &AwsSettings) -> ConfigLoader {
        let mut environment = HashMap::from_iter(self.environment.clone());
        if settings.profile_name.is_some() {
            for name in [
                "AWS_ACCESS_KEY_ID",
                "AWS_SECRET_ACCESS_KEY",
                "AWS_SESSION_TOKEN",
            ] {
                environment.remove(name);
            }
        }
        let loader = self
            .sdk_loader(environment)
            .retry_config(RetryConfig::disabled())
            .region(settings.region_name.clone().map(Region::new));
        match &settings.profile_name {
            Some(profile) => loader.profile_name(profile),
            None => loader,
        }
    }

    pub async fn load(&self, settings: &AwsSettings) -> Result<Credentials, SourceError> {
        let configured = self.loader(settings).load().await;
        let provider = configured
            .credentials_provider()
            .ok_or(SourceError::MissingProvider)?;
        let supplied = provider
            .provide_credentials()
            .await
            .map_err(SourceError::Provider)?;
        Ok(Credentials {
            access_key_id: SecretString::from(supplied.access_key_id().to_owned()),
            secret_access_key: SecretString::from(supplied.secret_access_key().to_owned()),
            session_token: supplied
                .session_token()
                .map(|token| SecretString::from(token.to_owned())),
        })
    }
}
