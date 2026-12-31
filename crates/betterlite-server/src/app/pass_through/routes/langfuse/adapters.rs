use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::virtual_key_routes::caller::RouteCaller;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_core::api::request_principal_metadata::{Metadata, PrincipalFacts};
use betterlite_core::api::request_setup_options::callbacks::CallbackSettings;
use betterlite_core::api::request_setup_options::error::RequestSetupOptionsError;
use betterlite_db::identity_rows::Payload;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::user_url::error::UserUrlError;
use betterlite_http::user_url::validate::{Resolve, UrlValidator};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_server_passthrough::langfuse_passthrough::{
    KeyAuthPort, LangfuseRelay, LangfuseRelayCall, LoggingSettingsPort, SecretPort, UrlGuardPort,
};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};

use super::intake::{CredentialBudget, Phases};
use crate::app::pass_through::ports::vertex::RelayAdapter;
use crate::key_persistence::json::decision_from;
use crate::passthrough_route_factory::EndpointCall;
use crate::passthrough_saas_routes::forward::route_params;
use crate::vertex_passthrough_routes::deps::VertexKeyAuth;

pub(super) struct KeyAuthAdapter {
    pub(super) auth: Arc<dyn VertexKeyAuth>,
}

#[async_trait]
impl KeyAuthPort for KeyAuthAdapter {
    async fn authenticate(
        &self,
        bearer_key: &str,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, ProxyException> {
        let key = SecretString::from(bearer_key);
        let principal = self
            .auth
            .authenticate(&key, request)
            .await
            .map_err(|failure| as_proxy_exception(&failure).exception().clone())?;
        if let Some(phases) = request.extensions().get::<Arc<Phases>>() {
            phases.credentials.pause().await;
        }
        Ok(principal)
    }
}

#[async_trait]
impl LangfuseRelay for RelayAdapter {
    async fn relay(&self, call: LangfuseRelayCall<'_>) -> Result<Response, Box<ProxyException>> {
        if let Some(phases) = call.request.extensions().get::<Arc<Phases>>() {
            phases.relay.pause().await;
        }
        let mut params = route_params(
            call.endpoint.to_owned(),
            call.target.to_owned(),
            call.custom_headers,
            None,
            None,
        );
        params.query_params = Some(call.query_params);
        self.routes
            .call_route(
                params,
                EndpointCall {
                    request: call.request,
                    response: call.response,
                    auth: call.auth,
                    subpath: None,
                },
            )
            .await
    }
}

#[async_trait]
pub(super) trait LoggingSettings: Send + Sync {
    async fn settings(
        &self,
        principal: &PrincipalFacts,
    ) -> Result<Option<CallbackSettings>, CallbackError>;
}

pub(super) struct CallbackVarsAdapter<S> {
    pub(super) source: S,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CallbackError {
    #[error("invalid Langfuse callback settings")]
    Settings(#[source] RequestSetupOptionsError),
    #[error("default_team_settings.callback_vars must be a mapping")]
    TeamVariables,
    #[error("unknown default_team_settings.callback_vars field {name}")]
    Unknown { name: String },
    #[error("invalid type for default_team_settings.callback_vars.{name}")]
    Type { name: String },
    #[error("could not resolve a team callback secret")]
    Secret(#[source] SecretLookupError),
}

// This port has no error arm. An incomplete dynamic destination makes the handler reject before reading proxy keys.
pub(super) fn incomplete_destination(error: &CallbackError) -> IndexMap<String, SecretString> {
    tracing::warn!(%error, "refusing to fall back to the proxy's Langfuse credentials");
    IndexMap::from([("langfuse_host".to_owned(), SecretString::from(""))])
}

fn callback_metadata(payload: &Payload) -> Metadata {
    payload
        .0
        .iter()
        .map(|(name, value)| (name.clone(), decision_from(value)))
        .collect()
}

fn callback_principal(key: &UserAPIKeyAuth) -> PrincipalFacts {
    let caller = RouteCaller::of_key(key);
    PrincipalFacts {
        team_id: caller.team_id.map(str::to_owned),
        metadata: caller.metadata.map(callback_metadata).unwrap_or_default(),
        team_metadata: caller.team_metadata.map(callback_metadata),
        project_metadata: None,
        organization_metadata: None,
        api_key_hash: None,
        is_session_token: false,
        key_alias: None,
        team_alias: None,
        project_id: None,
        project_alias: None,
        org_id: None,
        organization_alias: None,
        user_id: None,
        user_email: None,
        end_user_id: None,
        request_route: None,
        agent_id: None,
        invoked_agent_id: None,
        managed_agent_context: None,
        matched_model_access_groups: Vec::new(),
        spend: Decimal::ZERO,
        max_budget: None,
        user_spend: None,
        user_max_budget: None,
        team_spend: None,
        team_max_budget: None,
        end_user_max_budget: None,
        budget_reset_at: None,
        budget_reservation: None,
    }
}

#[async_trait]
impl<S: LoggingSettings> LoggingSettingsPort for CallbackVarsAdapter<S> {
    async fn callback_vars(&self, key: &UserAPIKeyAuth) -> Option<HashMap<String, String>> {
        let variables = match self.source.settings(&callback_principal(key)).await {
            Ok(found) => found?.callback_vars,
            Err(error) => incomplete_destination(&error),
        };
        if variables.is_empty() {
            return None;
        }
        Some(
            variables
                .into_iter()
                .map(|(name, value)| (name, value.expose_secret().to_owned()))
                .collect(),
        )
    }
}

// litellm.utils.get_secret over the server's one lookup, so a key management system answers before the environment
pub struct SecretAdapter {
    pub secrets: Arc<SecretLookup>,
    pub environment: Arc<BTreeMap<String, String>>,
}

#[async_trait]
#[async_trait]
impl SecretPort for SecretAdapter {
    async fn get_secret(&self, name: &str) -> Result<Option<String>, SecretLookupError> {
        if CredentialBudget::expired() {
            // The worker discards the entire expired result before the relay can resume.
            return Ok(None);
        }
        let found = self
            .secrets
            .get_secret(&self.environment, name, None)
            .await?;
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
        // A late team lookup can leave an unresolved secret name in the host field.
        if CredentialBudget::expired() {
            return Err(UserUrlError::Transport(TransportError::Rejected(
                HttpError::Timeout,
            )));
        }
        let validated = self.validator.validate_url(url).await?;
        Ok((validated.url, validated.host_header))
    }
}
