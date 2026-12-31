use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use serde::Deserialize;

use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::state::ServerState;

const CUSTOM_KEY_FIELD: &str = "litellm_key_header_name";

// get_litellm_virtual_key reads these two after this layer, and the filter drops the caller's own secret in them by value
const KEY_READ_HEADERS: [&str; 2] = ["authorization", "x-litellm-api-key"];

#[derive(Deserialize)]
struct EndpointHeaders {
    headers: Option<CallerKeyMapping>,
}

#[derive(Deserialize)]
struct CallerKeyMapping {
    litellm_user_api_key: Option<String>,
}

// _operator_configured_caller_key_header_names reads proxy_server.general_settings on each call
pub(super) fn current_caller_key_names(server: &ServerState) -> Vec<String> {
    let general = server.shared.config_sync.policy.general();
    let custom = general
        .get(CUSTOM_KEY_FIELD)
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let endpoints = general.get(PASS_THROUGH_FIELD).map(|listed| {
        // serde's error quotes the stored value, which may hold a credential, so only a fixed text is logged
        Option::<Vec<EndpointHeaders>>::deserialize(listed).unwrap_or_else(|_invalid| {
            tracing::warn!("general_settings.pass_through_endpoints is not a list of endpoints, so it names no caller key header");
            None
        })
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

// B3623's caller filter strips the startup names, so the names the current settings give leave here, after authentication
pub(super) async fn without_current_caller_keys(
    State(server): State<Arc<ServerState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers_mut();
    for name in current_caller_key_names(&server) {
        if !KEY_READ_HEADERS.contains(&name.as_str()) {
            headers.remove(name.as_str());
        }
    }
    next.run(request).await
}
