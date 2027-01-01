use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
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
    pub secrets: LiveSecrets,
}

impl PointFiveService {
    #[must_use]
    pub fn new(
        http: Arc<dyn UploadHttp>,
        url_check: Arc<dyn UploadUrlCheck>,
        secrets: LiveSecrets,
    ) -> Self {
        Self {
            http,
            url_check,
            sleeper: Arc::new(TokioSleeper),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            secrets,
        }
    }

    // secret_str's None for an empty text is the truthiness of LiteLLM's `or` chain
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
        self.secrets
            .secret_str(POINTFIVE_API_KEY_VARIABLE)
            .await
            .map_err(PointFiveError::Secret)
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
        if let Some(url) = self.secrets.secret_str(POINTFIVE_API_URL_VARIABLE).await? {
            return Ok(url.expose_secret().to_owned());
        }
        Ok(DEFAULT_API_URL.to_owned())
    }

    // only an os.environ/ reference reaches the reader, so a literal key never becomes a manager read named after it
    async fn resolved_secret(
        &self,
        value: Option<&str>,
    ) -> Result<Option<SecretString>, PointFiveError> {
        let Some(text) = value else {
            return Ok(None);
        };
        if text.starts_with(ENV_REFERENCE_PREFIX) {
            return self
                .secrets
                .secret_str(text)
                .await
                .map_err(PointFiveError::Secret);
        }
        Ok(Some(SecretString::from(text)))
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
