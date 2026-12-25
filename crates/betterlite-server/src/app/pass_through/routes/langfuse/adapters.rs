use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::request_setup_options::{CallbackVarsDecryption, RequestSetupOptions};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::user_url::error::UserUrlError;
use betterlite_http::user_url::validate::{Resolve, UrlValidator};
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_server_passthrough::langfuse_passthrough::{
    KeyAuthPort, LangfuseRelay, LangfuseRelayCall, LoggingSettingsError, LoggingSettingsPort,
    SecretPort, UrlGuardPort,
};
use secrecy::{ExposeSecret as _, SecretString};

use crate::app::pass_through::ports::vertex::{KeyAuthAdapter, RelayAdapter};
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_saas_routes::forward::route_params;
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

// _get_dynamic_logging_metadata(user_api_key_dict, proxy_config): the key's, the team's, the stored or the config.yaml team callback_vars
pub struct CallbackVarsAdapter<Ids, Decryption, Environment> {
    pub setup: RequestSetupOptions<Ids, Decryption, Environment>,
}

impl<Ids, Decryption, Environment> LoggingSettingsPort
    for CallbackVarsAdapter<Ids, Decryption, Environment>
where
    Ids: Send + Sync,
    Decryption: CallbackVarsDecryption + Send + Sync,
    Environment: EnvironmentLookup + Send + Sync,
{
    fn callback_vars(
        &self,
        key: &UserAPIKeyAuth,
    ) -> Result<Option<HashMap<String, String>>, LoggingSettingsError> {
        let principal: PrincipalFacts = serde_json::to_value(key)
            .and_then(serde_json::from_value)
            .map_err(LoggingSettingsError::Principal)?;
        // the core logs every skipped entry as LiteLLM's warning, so the route keeps no list
        let settings = self
            .setup
            .dynamic_logging_settings(&principal, &mut Vec::new())?;
        // the route iterates callback_vars, so an empty map and none read the same
        Ok(settings
            .filter(|found| !found.callback_vars.is_empty())
            .map(|found| {
                found
                    .callback_vars
                    .into_iter()
                    .map(|(name, value)| (name, value.expose_secret().to_owned()))
                    .collect()
            }))
    }
}

// create_pass_through_route(endpoint, target, custom_headers, query_params=dict(request.query_params)) over the server's one handler
#[async_trait]
impl LangfuseRelay for RelayAdapter {
    async fn relay(&self, call: LangfuseRelayCall<'_>) -> Result<Response, Box<ProxyException>> {
        let params = PassThroughRouteParams {
            query_params: Some(call.query_params),
            ..route_params(
                call.endpoint.to_owned(),
                call.target.to_owned(),
                call.custom_headers,
                None,
                None,
            )
        };
        let endpoint_call = EndpointCall {
            request: call.request,
            response: call.response,
            auth: call.auth,
            subpath: None,
        };
        self.routes.call_route(params, endpoint_call).await
    }
}
