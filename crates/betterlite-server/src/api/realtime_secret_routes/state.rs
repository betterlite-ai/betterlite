use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_config::api::realtime_http_calls::RealtimeHttpCallSettings;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use secrecy::{ExposeSecret as _, SecretString};

use crate::state::ServerState;

use super::hooks::RealtimeSecretHooks;

// The route's server handle, hook services and the request facts every step reads
pub(crate) struct RouteState {
    pub(crate) server: Arc<ServerState>,
    pub(crate) hooks: Arc<dyn RealtimeSecretHooks>,
    pub(crate) http: RealtimeHttpCallSettings,
    pub(crate) request_body: RequestBodySettings,
    pub(crate) known_models: BTreeSet<String>,
    pub(crate) max_recurse_depth: i64,
}

impl RouteState {
    pub(crate) fn new(server: &Arc<ServerState>, hooks: Arc<dyn RealtimeSecretHooks>) -> Self {
        let config = &server.config;
        let resource = &config.sections.resource_sdk_settings;
        let http = RealtimeHttpCallSettings {
            api_base: non_empty_text(resource.api_base.as_deref()),
            api_key: non_empty_secret(resource.api_key.as_ref()),
            openai_key: non_empty_secret(resource.openai_key.as_ref()),
            openai_api_base: non_empty_text(resource.openai_api_base.as_deref()),
            openai_api_key: non_empty_secret(resource.openai_api_key.as_ref()),
            azure_api_base: non_empty_text(resource.azure_api_base.as_deref()),
            azure_api_key: non_empty_secret(resource.azure_api_key.as_ref()),
            azure_api_version: non_empty_text(resource.azure_api_version.as_deref()),
            request_timeout_seconds: config
                .litellm_settings
                .request_timeout
                .unwrap_or(RequestTimeout::DEFAULT_SECONDS),
        };
        Self {
            server: Arc::clone(server),
            hooks,
            http,
            request_body: config.sections.request_body,
            known_models: config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect(),
            max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
        }
    }
}

fn non_empty_text(value: Option<&str>) -> Option<String> {
    value.filter(|text| !text.is_empty()).map(str::to_owned)
}

fn non_empty_secret(value: Option<&SecretString>) -> Option<SecretString> {
    value
        .filter(|secret| !secret.expose_secret().is_empty())
        .cloned()
}
