use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::PointFiveError;
use crate::finops::pointfive::types::DEFAULT_API_URL;
use crate::finops::pointfive::upload::PointFiveUploadClient;
use crate::finops::pointfive::upload::sleeper::{TokioSleeper, UploadSleeper};
use crate::finops::pointfive::upload::transport::{DEFAULT_REQUEST_TIMEOUT, UploadHttp};
use crate::finops::pointfive::upload::url_check::UploadUrlCheck;

pub const ENV_REFERENCE_PREFIX: &str = "os.environ/";
pub const POINTFIVE_API_KEY_VARIABLE: &str = "POINTFIVE_API_KEY";
pub const POINTFIVE_API_URL_VARIABLE: &str = "POINTFIVE_API_URL";

#[async_trait]
pub trait UploadClientSource: Send + Sync {
    async fn upload_client(
        &self,
        params: &PointFiveInitParams,
    ) -> Result<PointFiveUploadClient, PointFiveError>;
}

pub struct PointFiveService {
    pub http: Arc<dyn UploadHttp>,
    pub url_check: Arc<dyn UploadUrlCheck>,
    pub sleeper: Arc<dyn UploadSleeper>,
    pub request_timeout: Duration,
    pub environment: Arc<dyn EnvironmentLookup + Send + Sync>,
    pub secrets: SecretLookup,
}

impl PointFiveService {
    #[must_use]
    pub fn new(
        http: Arc<dyn UploadHttp>,
        url_check: Arc<dyn UploadUrlCheck>,
        environment: Arc<dyn EnvironmentLookup + Send + Sync>,
    ) -> Self {
        Self {
            http,
            url_check,
            sleeper: Arc::new(TokioSleeper),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            environment,
            secrets: SecretLookup::environment_only(),
        }
    }

    async fn resolved_api_key(
        &self,
        params: &PointFiveInitParams,
    ) -> Result<Option<SecretString>, PointFiveError> {
        let configured = self
            .resolved_secret(
                params
                    .api_key
                    .as_ref()
                    .map(secrecy::ExposeSecret::expose_secret),
            )
            .await?
            .filter(|key| !key.expose_secret().is_empty());
        if configured.is_some() {
            return Ok(configured);
        }
        self.secret(POINTFIVE_API_KEY_VARIABLE).await
    }

    async fn resolved_api_url(
        &self,
        params: &PointFiveInitParams,
    ) -> Result<String, PointFiveError> {
        let configured = self
            .resolved_secret(params.api_url.as_deref())
            .await?
            .filter(|url| !url.expose_secret().is_empty());
        if let Some(url) = configured {
            return Ok(url.expose_secret().to_owned());
        }
        if let Some(url) = self.secret(POINTFIVE_API_URL_VARIABLE).await? {
            return Ok(url.expose_secret().to_owned());
        }
        Ok(DEFAULT_API_URL.to_owned())
    }

    // _resolved_secret: an os.environ/ reference that resolves to nothing stays unresolved
    async fn resolved_secret(
        &self,
        value: Option<&str>,
    ) -> Result<Option<SecretString>, PointFiveError> {
        let Some(text) = value else {
            return Ok(None);
        };
        if let Some(resolved) = self.secret(text).await? {
            return Ok(Some(resolved));
        }
        if text.starts_with(ENV_REFERENCE_PREFIX) {
            return Ok(None);
        }
        Ok(Some(SecretString::from(text)))
    }

    // secret: an empty environment value counts as unset, as Python's truthiness test would
    async fn secret(&self, name: &str) -> Result<Option<SecretString>, PointFiveError> {
        let environment = self.environment_variable(name);
        Ok(self
            .secrets
            .get_secret_str(&environment, name, None)
            .await?
            .filter(|value| !value.expose_secret().is_empty()))
    }

    fn environment_variable(&self, name: &str) -> BTreeMap<String, String> {
        let variable = name.strip_prefix(ENV_REFERENCE_PREFIX).unwrap_or(name);
        self.environment
            .lookup(variable)
            .map(|value| BTreeMap::from([(variable.to_owned(), value)]))
            .unwrap_or_default()
    }
}

#[async_trait]
impl UploadClientSource for PointFiveService {
    async fn upload_client(
        &self,
        params: &PointFiveInitParams,
    ) -> Result<PointFiveUploadClient, PointFiveError> {
        let api_key = self
            .resolved_api_key(params)
            .await?
            .ok_or(PointFiveError::MissingApiKey)?;
        Ok(PointFiveUploadClient {
            api_key,
            api_url: self.resolved_api_url(params).await?,
            http: Arc::clone(&self.http),
            url_check: Arc::clone(&self.url_check),
            sleeper: Arc::clone(&self.sleeper),
            max_retries: params.max_upload_retries,
            request_timeout: self.request_timeout,
        })
    }
}
