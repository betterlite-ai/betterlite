use super::ports::UserEnvReader;
use super::resolution::identity;
use crate::mcp::upstream_auth::Headers;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::mcp_user_env_vars::error::UserEnvVarsError;
use betterlite_mcp::discovery_slots::clock::Clock;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::env_vars::{
    MCPMissingUserEnvVarsError, build_env_var_setup_url, collect_env_var_references,
    interpolate_headers, parse_admin_env_vars,
};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use thiserror::Error;
use tokio::time::Instant;

#[derive(Debug, Error)]
pub enum EnvError {
    #[error(
        "MCP per-user env vars require a database connection, but none is configured. Connect a database to your proxy to use per-user MCP env vars."
    )]
    NoDatabase,
    #[error(transparent)]
    Database(#[from] UserEnvVarsError),
    #[error(transparent)]
    Missing(#[from] MCPMissingUserEnvVarsError),
    #[error("could not read caller identity")]
    Identity(#[from] serde_json::Error),
}

pub struct UserEnvironment {
    pub(super) reader: Option<Arc<dyn UserEnvReader>>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) proxy_base_url: Option<String>,
    pub(super) cache: Mutex<IndexMap<(String, String), (Instant, Headers)>>,
}

impl UserEnvironment {
    pub async fn load_user_env(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
        force_refresh: bool,
    ) -> Result<Headers, EnvError> {
        let Some(user_id) = identity(auth)?.user.filter(|value| !value.is_empty()) else {
            return Ok(Headers::new());
        };
        let key = (user_id, server.fields.server_id.clone());
        if !force_refresh {
            let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((at, values)) = cache.get(&key)
                && self.clock.now().saturating_duration_since(*at) < Duration::from_secs(60)
            {
                return Ok(values.clone());
            }
        }
        let values = self
            .reader
            .as_ref()
            .ok_or(EnvError::NoDatabase)?
            .read(&key.0, &key.1)
            .await?;
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.shift_remove(&key);
        if cache.len() >= 4096 {
            cache.shift_remove_index(0);
        }
        cache.insert(key, (self.clock.now(), values.clone()));
        drop(cache);
        Ok(values)
    }

    pub fn invalidate_user_env(&self, user_id: &str, server_id: &str) {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shift_remove(&(user_id.to_owned(), server_id.to_owned()));
    }

    pub async fn static_headers(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
        raise_on_missing: bool,
    ) -> Result<Option<Headers>, EnvError> {
        let Some(headers) = &server.fields.static_headers else {
            return Ok(None);
        };
        let (mut globals, users) = declarations(server);
        globals.retain(|_key, value| !value.is_empty());
        let referenced = collect_env_var_references(headers.values().map(String::as_str));
        let required: BTreeSet<_> = referenced
            .intersection(&users)
            .filter(|name| !globals.contains_key(*name))
            .cloned()
            .collect();
        let mut values = if required.is_empty() {
            Headers::new()
        } else {
            self.user_values(server, auth, raise_on_missing).await?
        };
        if raise_on_missing && !missing(&required, &values).is_empty() {
            values = self.load_user_env(server, auth, true).await?;
            let absent = missing(&required, &values);
            if !absent.is_empty() {
                return Err(self.missing_error(server, absent));
            }
        }
        let mut variables: BTreeMap<_, _> = values
            .iter()
            .filter(|(name, _value)| users.contains(*name))
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
            .collect();
        variables.extend(globals);
        Ok(Some(
            interpolate_headers(headers, &variables)
                .into_iter()
                .map(|(name, value)| (name, SecretString::from(value)))
                .collect(),
        ))
    }

    async fn user_values(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
        raise_on_missing: bool,
    ) -> Result<Headers, EnvError> {
        match self.load_user_env(server, auth, false).await {
            Ok(found) => Ok(found),
            Err(error) if raise_on_missing => Err(error),
            Err(error) => {
                tracing::warn!(
                    "MCPServerManager: best-effort user env var load failed for server={}: {error}",
                    server.fields.server_id
                );
                Ok(Headers::new())
            }
        }
    }

    fn missing_error(&self, server: &MCPServer, absent: Vec<String>) -> EnvError {
        EnvError::Missing(MCPMissingUserEnvVarsError {
            server_id: server.fields.server_id.clone(),
            server_name: Some(
                server
                    .fields
                    .server_name
                    .clone()
                    .unwrap_or_else(|| server.fields.name.clone()),
            ),
            missing: absent,
            setup_url: build_env_var_setup_url(
                self.proxy_base_url.as_deref(),
                &server.fields.server_id,
            ),
        })
    }
}

#[must_use]
pub fn references_user_env(server: &MCPServer) -> bool {
    let Some(headers) = &server.fields.static_headers else {
        return false;
    };
    let (_globals, users) = declarations(server);
    !collect_env_var_references(headers.values().map(String::as_str)).is_disjoint(&users)
}

fn declarations(server: &MCPServer) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let entries = server.fields.env_vars.as_ref().map(|values| {
        values
            .iter()
            .cloned()
            .map(JsonValue::Object)
            .collect::<Vec<_>>()
    });
    let (globals, users) = parse_admin_env_vars(entries.as_deref());
    (globals, users.into_iter().map(|spec| spec.name).collect())
}

fn missing(required: &BTreeSet<String>, values: &Headers) -> Vec<String> {
    required
        .iter()
        .filter(|name| {
            values
                .get(*name)
                .is_none_or(|value| value.expose_secret().is_empty())
        })
        .cloned()
        .collect()
}

mod tests;
