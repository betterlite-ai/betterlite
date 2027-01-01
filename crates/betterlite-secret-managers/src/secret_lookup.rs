use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use secrecy::{ExposeSecret as _, SecretString};

use crate::secret_helpers::{SecretManagerReadState, manager_read_is_enabled};
use crate::secret_read_dispatch::ReadMode;
use error::SecretLookupError;
use manager::ManagerState;
use manager::SharedManager;
use no_oidc::NoOidcSources;
use ports::{AzureOidcTokens, OidcClock, OidcHttp, OidcTokenCache};

pub mod error;
pub mod github_response;
pub mod live;
pub mod manager;
mod no_oidc;
pub mod oidc;
mod os_environ;
pub mod ports;
mod values;

mod tests;

const OIDC_PREFIX: &str = "oidc/";

#[derive(Debug, Clone)]
pub enum SecretValue {
    Text(SecretString),
    Bool(bool),
}

impl SecretValue {
    fn into_text(self) -> Option<SecretString> {
        match self {
            Self::Text(text) => Some(text),
            Self::Bool(_) => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(flag) => Some(*flag),
            Self::Text(text) => text_to_bool(text.expose_secret()),
        }
    }
}

pub enum ManagerSource<'snapshot> {
    Live,
    Snapshot(Option<&'snapshot ManagerState>),
}

pub type Environment = BTreeMap<String, String>;

pub struct SecretRequest<'request> {
    pub source: ManagerSource<'request>,
    pub env: &'request Environment,
    pub name: &'request str,
}

pub type SecretResult = Result<Option<SecretValue>, SecretLookupError>;

#[derive(Clone, Copy)]
pub enum TokenScope {
    Shared,
    Snapshot,
}

pub struct SecretLookup {
    pub manager: SharedManager,
    pub oidc_http: Arc<dyn OidcHttp>,
    pub azure_tokens: Arc<dyn AzureOidcTokens>,
    pub clock: Arc<dyn OidcClock>,
    pub oidc_cache: OidcTokenCache,
}

impl Clone for SecretLookup {
    fn clone(&self) -> Self {
        self.with_tokens(TokenScope::Snapshot)
    }
}

impl SecretLookup {
    #[must_use]
    pub fn with_tokens(&self, scope: TokenScope) -> Self {
        let oidc_cache = match scope {
            TokenScope::Shared => Arc::clone(&self.oidc_cache),
            TokenScope::Snapshot => {
                let cache = self
                    .oidc_cache
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Arc::new(Mutex::new(cache.clone()))
            }
        };
        Self {
            manager: Arc::clone(&self.manager),
            oidc_http: Arc::clone(&self.oidc_http),
            azure_tokens: Arc::clone(&self.azure_tokens),
            clock: Arc::clone(&self.clock),
            oidc_cache,
        }
    }

    // an os.environ/ name reads the given environment and an oidc/ name fails
    #[must_use]
    pub fn environment_only() -> Self {
        Self {
            manager: Arc::default(),
            oidc_http: Arc::new(NoOidcSources),
            azure_tokens: Arc::new(NoOidcSources),
            clock: Arc::new(NoOidcSources),
            oidc_cache: OidcTokenCache::default(),
        }
    }

    pub async fn get_secret(
        &self,
        env: &Environment,
        secret_name: &str,
        _default_value: Option<SecretValue>,
    ) -> SecretResult {
        self.resolve(SecretRequest {
            source: ManagerSource::Live,
            env,
            name: secret_name,
        })
        .await
    }

    pub async fn resolve(&self, request: SecretRequest<'_>) -> SecretResult {
        self.resolve_with_mode(
            request.source,
            request.env,
            request.name,
            ReadMode::Standard,
        )
        .await
    }

    async fn resolve_with_mode<'request>(
        &self,
        source: ManagerSource<'request>,
        env: &'request Environment,
        name: &'request str,
        mode: ReadMode,
    ) -> SecretResult {
        let resolved_name = os_environ::resolve(name);
        if let Some(oidc_name) = resolved_name.strip_prefix(OIDC_PREFIX) {
            return oidc::read(self, env, &resolved_name, oidc_name).await;
        }
        let current;
        let snapshot = match source {
            ManagerSource::Live => {
                current = self
                    .manager
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                current.as_deref()
            }
            ManagerSource::Snapshot(state) => state,
        };
        let managed = snapshot.filter(|state| {
            manager_read_is_enabled(SecretManagerReadState {
                client_exists: true,
                settings_exist: state.settings.is_some(),
                access_mode: state.access_mode,
                hosted_keys: state.hosted_keys.as_deref(),
            })
        });
        if let Some(manager) = managed {
            return Ok(manager::read(manager, env, &resolved_name, mode).await);
        }
        Ok(env
            .get(&resolved_name)
            .map(|text| values::environment_value(text)))
    }

    pub async fn get_secret_str(
        &self,
        environment: &Environment,
        name: &str,
        fallback: Option<SecretValue>,
    ) -> Result<Option<SecretString>, SecretLookupError> {
        Ok(self
            .get_secret(environment, name, fallback)
            .await?
            .and_then(SecretValue::into_text))
    }

    // get_secret_str in the given read mode, with an empty text read as unset
    async fn live_str(
        &self,
        environment: &Environment,
        name: &str,
        mode: ReadMode,
    ) -> Result<Option<SecretString>, SecretLookupError> {
        let value = self
            .resolve_with_mode(ManagerSource::Live, environment, name, mode)
            .await?;
        Ok(value
            .and_then(SecretValue::into_text)
            .filter(|text| !text.expose_secret().is_empty()))
    }

    pub async fn get_secret_bool(
        &self,
        env: &Environment,
        name: &str,
        default_value: Option<bool>,
    ) -> Result<Option<bool>, SecretLookupError> {
        let fallback = default_value.map(SecretValue::Bool);
        let value = self.get_secret(env, name, fallback).await?;
        Ok(value.as_ref().and_then(SecretValue::as_bool))
    }
}

#[must_use]
pub fn text_to_bool(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
