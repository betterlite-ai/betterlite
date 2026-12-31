use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use secrecy::SecretString;
use serde::Deserialize;
use serde_with::de::DeserializeAsWrap;
use serde_with::{DefaultOnError, serde_as};

use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::state::ServerState;
use crate::vertex_passthrough_routes::deps::VertexKeyAuth;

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

// A reload can move the same caller key between the custom header and an endpoint mapping.
pub(super) fn current_caller_key_names(server: &ServerState) -> Vec<String> {
    let general = server.shared.config_sync.policy.general();
    let custom = general
        .get("litellm_key_header_name")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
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

// LiteLLM drops these names from the forwarded headers whatever their value, so they leave the request once the route's key check has read the key
pub(super) struct CallerKeyAuth {
    pub(super) server: Arc<ServerState>,
    pub(super) startup: Option<String>,
    pub(super) auth: Arc<dyn VertexKeyAuth>,
}

#[async_trait]
impl VertexKeyAuth for CallerKeyAuth {
    async fn authenticate(
        &self,
        api_key: &SecretString,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let authenticated = self.auth.authenticate(api_key, request).await?;
        let headers = request.headers_mut();
        let startup = self.startup.iter().map(|name| name.to_lowercase());
        for name in startup.chain(current_caller_key_names(&self.server)) {
            headers.remove(name.as_str());
        }
        Ok(authenticated)
    }
}
