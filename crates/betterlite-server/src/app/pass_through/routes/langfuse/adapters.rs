use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::user_url::error::UserUrlError;
use betterlite_http::user_url::validate::{Resolve, UrlValidator};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_server_passthrough::langfuse_passthrough::{KeyAuthPort, SecretPort, UrlGuardPort};
use secrecy::{ExposeSecret as _, SecretString};

use crate::app::pass_through::ports::vertex::KeyAuthAdapter;
use crate::vertex_passthrough_routes::deps::VertexKeyAuth;

// user_api_key_auth(request=request, api_key=...) is the Vertex route's explicit-key check, and its failure becomes the ProxyException LiteLLM raises
#[async_trait]
impl KeyAuthPort for KeyAuthAdapter {
    async fn authenticate(
        &self,
        bearer_key: &str,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, ProxyException> {
        let key = SecretString::from(bearer_key.to_owned());
        VertexKeyAuth::authenticate(self, &key, request)
            .await
            .map_err(|failure| as_proxy_exception(&failure).exception().clone())
    }
}

// litellm.utils.get_secret over the server's one lookup, so a key management system answers before the environment
pub struct SecretAdapter {
    pub secrets: Arc<SecretLookup>,
    pub environment: BTreeMap<String, String>,
}

impl SecretPort for SecretAdapter {
    fn get_secret(&self, name: &str) -> Result<Option<String>, SecretLookupError> {
        let found = self.secrets.get_secret(&self.environment, name, None)?;
        Ok(found.map(|value| match value {
            SecretValue::Text(text) => text.expose_secret().to_owned(),
            // get_secret turns an environment "true" or "false" into a Python bool, which the Basic header f-string prints capitalized
            SecretValue::Bool(flag) => String::from(if flag { "True" } else { "False" }),
        }))
    }
}

// validate_url under the user_url_policy section and the TLS verification the server resolved at startup
pub struct UrlGuardAdapter<R> {
    validator: UrlValidator<R>,
}

impl<R> UrlGuardAdapter<R>
where
    R: Resolve,
{
    #[must_use]
    pub fn from_config(config: &Config, verification: &Verification, resolver: R) -> Self {
        let policy = &config.sections.user_url_policy;
        Self {
            validator: UrlValidator::new(resolver, &policy.user_url_allowed_hosts, verification),
        }
    }
}

#[async_trait]
impl<R> UrlGuardPort for UrlGuardAdapter<R>
where
    R: Resolve,
{
    async fn validate_url(&self, url: &str) -> Result<(String, String), UserUrlError> {
        let validated = self.validator.validate_url(url).await?;
        Ok((validated.url, validated.host_header))
    }
}
