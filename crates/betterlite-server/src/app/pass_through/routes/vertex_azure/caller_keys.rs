use std::sync::Arc;

use async_trait::async_trait;
use axum::response::Response;
use serde::Deserialize;
use serde_with::de::DeserializeAsWrap;
use serde_with::{DefaultOnError, serde_as};

use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::state::ServerState;
use crate::vertex_passthrough_routes::deps::{RelayError, VertexRelay, VertexRelayCall};

const CUSTOM_KEY_FIELD: &str = "litellm_key_header_name";

// LiteLLM's isinstance checks skip one entry, headers map or name of another type and keep the rest
#[serde_as]
#[derive(Default, Deserialize)]
struct EndpointHeaders {
    #[serde(default)]
    #[serde_as(as = "DefaultOnError")]
    headers: Option<CallerKeyMapping>,
}

#[serde_as]
#[derive(Default, Deserialize)]
struct CallerKeyMapping {
    #[serde(default)]
    #[serde_as(as = "DefaultOnError")]
    litellm_user_api_key: Option<String>,
}

type StoredEndpoints = DeserializeAsWrap<Option<Vec<EndpointHeaders>>, Option<Vec<DefaultOnError>>>;

// _operator_configured_caller_key_header_names reads proxy_server.general_settings on each call
pub(super) fn current_caller_key_names(server: &ServerState) -> Vec<String> {
    let general = server.shared.config_sync.policy.general();
    let custom = general
        .get(CUSTOM_KEY_FIELD)
        .and_then(|value| String::deserialize(value).ok());
    let endpoints = general.get(PASS_THROUGH_FIELD).map(|listed| {
        // serde's error quotes the stored value, which may hold a credential, so only a fixed text is logged
        StoredEndpoints::deserialize(listed).map_or_else(
            |_invalid| {
                tracing::warn!("general_settings.pass_through_endpoints is not a list of endpoints, so it names no caller key header");
                None
            },
            DeserializeAsWrap::into_inner,
        )
    });
    drop(general);
    custom
        .into_iter()
        .chain(
            endpoints
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|endpoint| endpoint.headers?.litellm_user_api_key),
        )
        .map(|name| name.to_lowercase())
        .collect()
}

// runs after both key checks: the startup and current caller key names leave the raw request, and the forwarded headers lose the values the caller sent under them
pub(super) struct CallerKeyRelay {
    pub(super) server: Arc<ServerState>,
    pub(super) startup: Option<String>,
    pub(super) relay: Arc<dyn VertexRelay>,
}

#[async_trait]
impl VertexRelay for CallerKeyRelay {
    async fn relay(&self, mut call: VertexRelayCall<'_>) -> Result<Response, RelayError> {
        let startup = self.startup.iter().map(|name| name.to_lowercase());
        for name in startup.chain(current_caller_key_names(&self.server)) {
            let sent = call.request.headers_mut().remove(name.as_str());
            // the gateway's own Authorization carries another value, so only the caller's copy goes
            if call.custom_headers.get(name.as_str()) == sent.as_ref() {
                call.custom_headers.remove(name.as_str());
            }
        }
        self.relay.relay(call).await
    }
}
