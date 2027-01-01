use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_config::api::realtime_http_calls::RealtimeHttpCallSettings;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;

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
        let request_timeout = config
            .litellm_settings
            .request_timeout
            .unwrap_or(RequestTimeout::DEFAULT_SECONDS);
        Self {
            server: Arc::clone(server),
            hooks,
            http: RealtimeHttpCallSettings::from_config(config, request_timeout),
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
