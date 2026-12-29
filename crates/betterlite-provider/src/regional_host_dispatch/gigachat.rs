use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::regional_host_keys::Settings as RegionalKeys;
use betterlite_config::sections::user_url_policy::Settings as UserUrlPolicy;
use betterlite_config::tls::Verification;
use betterlite_http::gigachat_tokens::authenticator::{
    ACCESS_TOKEN_VARIABLE, API_KEY_VARIABLE, CREDENTIALS_VARIABLE,
};
use betterlite_http::gigachat_tokens::error::GigachatAuthError;
use betterlite_http::gigachat_tokens::request::GigachatTokenRequest;
use betterlite_http::gigachat_tokens::tokens::GigachatTokens;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_openai::gigachat_chat::config::{
    GigachatBearer, GigachatChatConfig, GigachatImageUploader,
};
use betterlite_openai::gigachat_chat::error::GigaChatError;
use betterlite_openai::gigachat_files::download::ImageDownloader;
use betterlite_openai::gigachat_files::{
    GigachatFileTransport, GigachatFileUploader, GigachatFilesConfig,
};
use betterlite_openai::gigachat_utils::{
    API_BASE_VARIABLE, IdSource, UuidIds, environment_base, get_api_base,
};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::context::first_secret;
use super::gateway::failure;
use crate::operation::OperationError;

static UUID_IDS: UuidIds = UuidIds;

// B8177's bearer over B7325's token service: the service swaps the credentials for a token and caches it
pub struct GigachatTokenBearer {
    pub(super) tokens: Arc<dyn GigachatTokens>,
}

#[async_trait]
impl GigachatBearer for GigachatTokenBearer {
    async fn access_token(
        &self,
        credentials: Option<&SecretString>,
    ) -> Result<SecretString, GigaChatError> {
        let request = GigachatTokenRequest {
            access_token: None,
            credentials: credentials.cloned(),
            scope: None,
            auth_url: None,
        };
        self.tokens
            .access_token(&request)
            .await
            .map_err(|error| auth_error(&error))
    }
}

pub(super) struct FixedBearer(pub(super) SecretString);

#[async_trait]
impl GigachatBearer for FixedBearer {
    async fn access_token(
        &self,
        _credentials: Option<&SecretString>,
    ) -> Result<SecretString, GigaChatError> {
        Ok(self.0.clone())
    }
}

// An exhausted completion key chain must not be retried by the OAuth service.
pub(super) async fn chat_token(
    secrets: &LiveSecrets,
    tokens: &Arc<dyn GigachatTokens>,
    credentials: Option<&SecretString>,
) -> Result<SecretString, GigaChatError> {
    if let Some(key) = credentials {
        let bearer = GigachatTokenBearer {
            tokens: Arc::clone(tokens),
        };
        return bearer.access_token(Some(key)).await;
    }
    secrets
        .secret_str(ACCESS_TOKEN_VARIABLE)
        .await
        .map_err(|source| auth_error(&GigachatAuthError::Secret { source }))?
        .ok_or_else(|| auth_error(&GigachatAuthError::MissingCredentials))
}

// _complete_gigachat's key chain, read on every call: the passed key (a router call already carries get_llm_provider's GIGACHAT_API_KEY there), GIGACHAT_API_KEY, litellm.api_key, litellm.gigachat_key, then GIGACHAT_CREDENTIALS
pub async fn completion_key(
    secrets: &LiveSecrets,
    passed: Option<&SecretString>,
    settings: &RegionalKeys,
) -> Result<Option<SecretString>, SecretLookupError> {
    if let Some(key) = passed.filter(|key| !key.expose_secret().is_empty()) {
        return Ok(Some(key.clone()));
    }
    if let Some(key) = secrets.secret_str(API_KEY_VARIABLE).await? {
        return Ok(Some(key));
    }
    if let Some(key) = first_secret([settings.api_key.as_ref(), settings.gigachat_key.as_ref()]) {
        return Ok(Some(key));
    }
    secrets.secret_str(CREDENTIALS_VARIABLE).await
}

// the key and the base one GigaChat chat or embedding call reads through the live reader before anything else runs
pub(crate) struct LiveCall {
    pub(crate) key: Option<SecretString>,
    pub(crate) base: Option<String>,
}

pub(crate) async fn live_call(
    secrets: &LiveSecrets,
    settings: &RegionalKeys,
    passed: Option<&SecretString>,
    api_base: Option<&str>,
) -> Result<LiveCall, OperationError> {
    let key = completion_key(secrets, passed, settings)
        .await
        .map_err(|_source| read_failure("GIGACHAT_API_KEY or GIGACHAT_CREDENTIALS"))?;
    let base = environment_base(secrets, api_base)
        .await
        .map_err(|_source| read_failure(API_BASE_VARIABLE))?;
    Ok(LiveCall {
        key,
        base: Some(get_api_base(api_base, base.as_deref())),
    })
}

// the message and the log line name the variable only, never a value or a manager answer
fn read_failure(names: &str) -> OperationError {
    tracing::error!("GigaChat could not read {names} through the secret lookup");
    failure(format!(
        "{names} could not be read through the secret lookup"
    ))
}

fn auth_error(error: &GigachatAuthError) -> GigaChatError {
    GigaChatError {
        status_code: error.status_code().as_u16(),
        message: error.to_string(),
        headers: None,
        source: None,
    }
}

// the upload goes out on the outbound client, which verifies the operator's certificate
pub struct ProxiedGigachatTransport(pub ProxiedClient);

impl GigachatFileTransport for ProxiedGigachatTransport {
    async fn upload(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        self.0.send_buffered(request).await
    }
}

pub struct GigachatFilesSettings<'settings> {
    pub api_base: Option<&'settings str>,
    // Chat supplies the resolved base even for the default endpoint. Standalone uploads can omit it.
    pub api_base_env: Option<&'settings str>,
    pub credentials: Option<&'settings SecretString>,
}

// the dependencies the uploader is built from, each injected by the caller that keeps the uploader alive
pub struct GigachatUploadDeps<'deps> {
    pub client: &'deps ProxiedClient,
    pub urls: &'deps UserUrlFetcher<SystemResolver>,
    pub bearer: Arc<dyn GigachatBearer>,
    pub ids: Arc<dyn IdSource>,
}

// B9996 takes the download out of the transport; the uploader holds the downloader built from the user url policy
pub fn uploader(
    deps: &GigachatUploadDeps<'_>,
    settings: &GigachatFilesSettings<'_>,
    capacity: usize,
) -> GigachatFileUploader<ProxiedGigachatTransport, SystemResolver> {
    let config = GigachatFilesConfig {
        bearer: Arc::clone(&deps.bearer),
        ids: Arc::clone(&deps.ids),
        credentials: settings.credentials.cloned(),
        api_base: settings.api_base.map(str::to_owned),
        api_base_env: settings.api_base_env.map(str::to_owned),
        downloader: ImageDownloader {
            urls: deps.urls.clone(),
            client: deps.client.clone(),
        },
    };
    GigachatFileUploader::new(
        ProxiedGigachatTransport(deps.client.clone()),
        config,
        capacity,
    )
}

// the downloader fetches an image url under the user url policy and the outbound client's body limit
#[must_use]
pub fn image_downloader(
    client: &ProxiedClient,
    policy: &UserUrlPolicy,
) -> ImageDownloader<SystemResolver> {
    ImageDownloader {
        urls: UserUrlFetcher {
            validator: UrlValidator::new(
                SystemResolver,
                &policy.user_url_allowed_hosts,
                &Verification::Enabled,
            ),
            validation: policy.user_url_validation,
        },
        client: client.clone(),
    }
}

pub trait ChatUploads: GigachatImageUploader {
    fn chat_bearer(&self) -> Option<&dyn GigachatBearer> {
        None
    }
}

// Header validation runs before message conversion, so both can borrow the same attempt.
pub fn chat_config<'deps>(
    bearer: &'deps dyn GigachatBearer,
    uploader: &'deps dyn ChatUploads,
) -> GigachatChatConfig<'deps> {
    GigachatChatConfig {
        bearer: uploader.chat_bearer().unwrap_or(bearer),
        uploader,
        ids: &UUID_IDS,
    }
}
