use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use secrecy::{ExposeSecret as _, SecretString};

use crate::secret_helpers::{SecretManagerReadState, manager_read_is_enabled};
use error::SecretLookupError;
use manager::ManagerState;
use manager::SharedManager;
use no_oidc::NoOidcSources;
use ports::{AzureOidcTokens, OidcClock, OidcHttp, OidcTokenCache};

pub mod error;
pub mod github_response;
pub mod manager;
mod no_oidc;
mod oidc;
mod os_environ;
pub mod ports;
mod values;

mod tests;

const OIDC_PREFIX: &str = "oidc/";

enum ResolvedSecretName {
    Token(Option<SecretValue>),
    Name(String),
}

#[derive(Debug, Clone)]
pub enum SecretValue {
    Text(SecretString),
    Bool(bool),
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
        let tokens = self
            .oidc_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Self {
            manager: Arc::clone(&self.manager),
            oidc_http: Arc::clone(&self.oidc_http),
            azure_tokens: Arc::clone(&self.azure_tokens),
            clock: Arc::clone(&self.clock),
            oidc_cache: Mutex::new(tokens),
        }
    }
}

impl SecretLookup {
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

    pub fn get_secret(
        &self,
        env: &BTreeMap<String, String>,
        secret_name: &str,
        _default_value: Option<SecretValue>,
    ) -> Result<Option<SecretValue>, SecretLookupError> {
        let resolved_name = match self.resolve_secret_name(env, secret_name)? {
            ResolvedSecretName::Token(token) => return Ok(token),
            ResolvedSecretName::Name(name) => name,
        };
        let current = self
            .manager
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(Self::read_resolved(current.as_deref(), env, &resolved_name))
    }

    fn resolve_secret_name(
        &self,
        env: &BTreeMap<String, String>,
        secret_name: &str,
    ) -> Result<ResolvedSecretName, SecretLookupError> {
        let resolved_name = os_environ::resolve(secret_name);
        let Some(oidc_name) = resolved_name.strip_prefix(OIDC_PREFIX) else {
            return Ok(ResolvedSecretName::Name(resolved_name));
        };
        let token = oidc::read(self, env, &resolved_name, oidc_name)?;
        Ok(ResolvedSecretName::Token(token))
    }

    pub fn get_secret_with_manager(
        &self,
        snapshot: Option<&ManagerState>,
        env: &BTreeMap<String, String>,
        secret_name: &str,
        _default_value: Option<SecretValue>,
    ) -> Result<Option<SecretValue>, SecretLookupError> {
        match self.resolve_secret_name(env, secret_name)? {
            ResolvedSecretName::Token(token) => Ok(token),
            ResolvedSecretName::Name(name) => Ok(Self::read_resolved(snapshot, env, &name)),
        }
    }

    fn read_resolved(
        snapshot: Option<&ManagerState>,
        env: &BTreeMap<String, String>,
        resolved_name: &str,
    ) -> Option<SecretValue> {
        let managed = snapshot.filter(|state| {
            manager_read_is_enabled(SecretManagerReadState {
                client_exists: true,
                settings_exist: state.settings.is_some(),
                access_mode: state.access_mode,
                hosted_keys: state.hosted_keys.as_deref(),
            })
        });
        if let Some(manager) = managed {
            return manager::read(manager, env, resolved_name);
        }
        env.get(resolved_name)
            .map(|text| values::environment_value(text))
    }

    pub fn get_secret_str(
        &self,
        environment: &BTreeMap<String, String>,
        name: &str,
        fallback: Option<SecretValue>,
    ) -> Result<Option<SecretString>, SecretLookupError> {
        let secret = self.get_secret(environment, name, fallback)?;
        match secret {
            Some(SecretValue::Text(text)) => Ok(Some(text)),
            Some(SecretValue::Bool(_)) | None => Ok(None),
        }
    }

    pub fn get_secret_bool(
        &self,
        env: &BTreeMap<String, String>,
        name: &str,
        default_value: Option<bool>,
    ) -> Result<Option<bool>, SecretLookupError> {
        let fallback = default_value.map(SecretValue::Bool);
        let value = self.get_secret(env, name, fallback)?;
        if let Some(SecretValue::Bool(flag)) = &value {
            return Ok(Some(*flag));
        }
        if let Some(SecretValue::Text(text)) = &value {
            return Ok(text_to_bool(text.expose_secret()));
        }
        Ok(None)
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
