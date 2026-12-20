use std::sync::PoisonError;

use axum::Json;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::loader::startup::process_environment;
pub(crate) use betterlite_server_base::caller_identity::Identity;
use serde::{Deserialize, Serialize};

use super::claim::{SALT_VARIABLE, issue_plugin_session_claim};
use super::proxy::PluginState;
use betterlite_server_base::auth_context::AuthContext;
pub(crate) use betterlite_server_base::caller_identity::{PROXY_ADMIN_ROLE, caller_identity};
use betterlite_server_base::error_body::unauthenticated;

const DEFAULT_PLUGIN_NAME: &str = "litellm-platform-plugin";
const SALT_MISSING_DETAIL: &str =
    "LITELLM_SALT_KEY is not configured; plugin iframe auth unavailable.";

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AuthTokenQuery {
    plugin_name: Option<String>,
}

#[derive(Serialize)]
struct PluginEntry {
    name: String,
    display_name: String,
    url: String,
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

#[derive(Serialize)]
struct SessionClaimBody {
    session_claim: String,
}

pub(crate) async fn list_plugins(
    State(state): State<PluginState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    let entries: Vec<PluginEntry> = {
        let plugins = state
            .registry
            .plugins
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        plugins
            .values()
            .map(|plugin| PluginEntry {
                name: plugin.name.clone(),
                display_name: plugin
                    .display_name
                    .clone()
                    .unwrap_or_else(|| plugin.name.clone()),
                url: plugin.url.clone(),
            })
            .collect()
    };
    Json(entries).into_response()
}

pub(crate) async fn plugin_auth_token(
    State(state): State<PluginState>,
    caller: Option<Extension<AuthContext>>,
    Query(query): Query<AuthTokenQuery>,
) -> Response {
    let Some(authenticated) = caller else {
        return unauthenticated();
    };
    // the salt is checked before the plugin name, so an unset salt answers 503 even for an unknown plugin
    let missing_salt = process_environment()
        .get(SALT_VARIABLE)
        .is_none_or(String::is_empty);
    if missing_salt {
        return json_detail(
            StatusCode::SERVICE_UNAVAILABLE,
            SALT_MISSING_DETAIL.to_owned(),
        );
    }
    let plugin_name = query.plugin_name.as_deref().unwrap_or(DEFAULT_PLUGIN_NAME);
    let plugins = state
        .registry
        .plugins
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let registered = plugins.contains_key(plugin_name);
    drop(plugins);
    if !registered {
        return json_detail(
            StatusCode::NOT_FOUND,
            format!("Plugin '{plugin_name}' is not registered."),
        );
    }
    claim_response(&authenticated.principal, plugin_name)
}

fn claim_response(principal: &Principal, plugin_name: &str) -> Response {
    let identity = match caller_identity(principal) {
        Ok(identity) => identity,
        Err(error) => {
            return json_detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("The caller identity could not be read: {error}"),
            );
        }
    };
    match issue_plugin_session_claim(
        plugin_name,
        identity.user_id.as_deref(),
        identity.user_role.as_deref(),
    ) {
        Ok(session_claim) => {
            (StatusCode::OK, Json(SessionClaimBody { session_claim })).into_response()
        }
        Err(error) => json_detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The plugin session claim could not be issued: {error}"),
        ),
    }
}

fn json_detail(status: StatusCode, detail: String) -> Response {
    let body = DetailBody { detail };
    let payload = Json(body);
    (status, payload).into_response()
}

mod tests;
