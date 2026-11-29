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

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use aws_credential_types::provider::error::CredentialsError;
    use aws_smithy_async::rt::sleep::{SharedAsyncSleep, TokioSleep};
    use aws_smithy_async::time::SharedTimeSource;
    use aws_smithy_runtime_api::client::http::{
        HttpConnector, HttpConnectorFuture, SharedHttpConnector, http_client_fn,
    };
    use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
    use aws_smithy_runtime_api::client::result::ConnectorError;
    use aws_types::os_shim_internal::Fs;
    use betterlite_config::sections::bedrock_settings::AwsSettings;
    use secrecy::ExposeSecret as _;

    use super::{NativeSources, SourceError};

    #[derive(Debug)]
    struct NoTraffic;

    impl HttpConnector for NoTraffic {
        fn call(&self, _: HttpRequest) -> HttpConnectorFuture {
            HttpConnectorFuture::ready(Err(ConnectorError::other(
                Box::new(io::Error::other(
                    "fixture transport rejected unexpected HTTP",
                )),
                None,
            )))
        }
    }

    fn native_sources(files: &[(&str, &str)], environment: &[(&str, &str)]) -> NativeSources {
        NativeSources {
            environment: environment
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            filesystem: Fs::from_slice(files),
            client: http_client_fn(|_, _| SharedHttpConnector::new(NoTraffic)),
            clock: SharedTimeSource::default(),
            sleep: SharedAsyncSleep::new(TokioSleep::new()),
            timeout: Duration::from_secs(5),
        }
    }

    #[test]
    fn source_error_debug_prints_its_display_text() {
        assert_eq!(
            format!("{:?}", SourceError::MissingProvider),
            "AWS credential provider is unavailable"
        );
        assert_eq!(
            format!(
                "{:?}",
                SourceError::Provider(CredentialsError::not_loaded("probe"))
            ),
            "AWS credential source failed"
        );
    }

    #[tokio::test]
    async fn load_reads_the_given_environment() {
        let sources = native_sources(
            &[],
            &[
                ("AWS_ACCESS_KEY_ID", "ambient"),
                ("AWS_SECRET_ACCESS_KEY", "private"),
                ("AWS_EC2_METADATA_DISABLED", "true"),
            ],
        );
        let credentials = sources.load(&AwsSettings::default()).await.unwrap();
        assert_eq!(credentials.access_key_id.expose_secret(), "ambient");
        assert_eq!(credentials.secret_access_key.expose_secret(), "private");
        assert!(credentials.session_token.is_none());
    }

    #[tokio::test]
    async fn a_profile_drops_the_inline_keys_and_reads_the_shared_file() {
        let sources = native_sources(
            &[(
                "/credentials",
                "[chosen]\naws_access_key_id = profile\naws_secret_access_key = private\n",
            )],
            &[
                ("AWS_SHARED_CREDENTIALS_FILE", "/credentials"),
                ("AWS_ACCESS_KEY_ID", "ignored"),
                ("AWS_SECRET_ACCESS_KEY", "ignored"),
                ("AWS_EC2_METADATA_DISABLED", "true"),
            ],
        );
        let settings = AwsSettings {
            profile_name: Some("chosen".to_owned()),
            ..AwsSettings::default()
        };
        let credentials = sources.load(&settings).await.unwrap();
        assert_eq!(credentials.access_key_id.expose_secret(), "profile");
        assert_eq!(credentials.secret_access_key.expose_secret(), "private");
        assert!(credentials.session_token.is_none());
    }
}
