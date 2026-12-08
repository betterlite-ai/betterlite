use std::collections::BTreeMap;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_key_lookup::{KeyIdentity, key_identity};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use serde::{Deserialize, Serialize};

use crate::proxy_config_state::error::ConfigStateError;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::json_body::decode_body;

use super::AdminError;
use super::ServerAdmin;
use super::ports::StoredConfig;

const LITELLM_SETTINGS: &str = "litellm_settings";
const PUBLIC_MCP_SERVERS: &str = "public_mcp_servers";
const UPDATED_MESSAGE: &str = "Successfully updated public mcp servers";

// LiteLLM's MakeMCPServersPublicRequest: a missing field or a non-list is FastAPI's 422
#[derive(Deserialize)]
struct MakeMCPServersPublicRequest {
    mcp_server_ids: Vec<String>,
}

// The body route 5 returns, its three keys in LiteLLM's order
#[derive(Serialize)]
struct MakePublicResponse {
    message: &'static str,
    public_mcp_servers: Vec<String>,
    updated_by: Option<String>,
}

// POST /v1/mcp/make_public: no B865 wrapper, and every failure is one guard that passes HTTP errors through
pub(super) async fn make_mcp_servers_public(
    State(state): State<ServerAdmin>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    match publish_request(&state, caller, &body).await {
        Ok(response) => (StatusCode::ACCEPTED, Json(response)).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn publish_request(
    state: &ServerAdmin,
    caller: Option<Extension<AuthContext>>,
    body: &Bytes,
) -> Result<MakePublicResponse, AdminError> {
    let request = decode_body::<MakeMCPServersPublicRequest>(body)?;
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let identity = source_key.as_ref().map(key_identity);
    publish_public(state, identity.as_ref(), request.mcp_server_ids).await
}

async fn publish_public(
    state: &ServerAdmin,
    identity: Option<&KeyIdentity>,
    ids: Vec<String>,
) -> Result<MakePublicResponse, AdminError> {
    // LiteLLM reads the stored config before it looks at the caller's role
    let config = state
        .config
        .get_config()
        .await
        .map_err(public_store_failure)?;
    let role = identity.and_then(|value| value.user_role);
    if role != Some(UserRole::ProxyAdmin) {
        // LiteLLM's f-string prints the role's value, or None when the key carries no role
        return Err(AdminError::PublicForbidden {
            role: role.map_or_else(|| String::from("None"), |value| value.to_string()),
        });
    }
    check_public_ids(state, &ids).await?;
    let updated = with_public_list(config, &ids)?;
    state
        .config
        .save_config(updated)
        .await
        .map_err(public_store_failure)?;
    state.public_servers.set(ids.clone()).await;
    let user_id = identity.and_then(|value| value.user_id.clone());
    tracing::debug!(
        "Updated public mcp servers to: {ids:?} by user: {}",
        user_id.as_deref().unwrap_or("None")
    );
    Ok(MakePublicResponse {
        message: UPDATED_MESSAGE,
        public_mcp_servers: ids,
        updated_by: user_id,
    })
}

// B4731's server_by_id with no client ip: a config server and a database server both count
async fn check_public_ids(state: &ServerAdmin, ids: &[String]) -> Result<(), AdminError> {
    let registry = state.registry.read().await;
    for id in ids {
        if registry.server_by_id(id, None).is_none() {
            return Err(AdminError::PublicNotFound {
                server_id: id.clone(),
            });
        }
    }
    Ok(())
}

// config["litellm_settings"]["public_mcp_servers"] = ids, creating a missing or null section first
fn with_public_list(mut config: StoredConfig, ids: &[String]) -> Result<StoredConfig, AdminError> {
    let mut section: BTreeMap<String, JsonValue> = match config.remove(LITELLM_SETTINGS) {
        Some(JsonValue::Object(fields)) => fields.into_iter().collect(),
        Some(JsonValue::Null) | None => BTreeMap::new(),
        Some(other) => {
            return Err(public_failure_message(format!(
                "litellm_settings must be an object, got {other}"
            )));
        }
    };
    let list = ids.iter().cloned().map(JsonValue::String).collect();
    section.insert(String::from(PUBLIC_MCP_SERVERS), JsonValue::Array(list));
    config.insert(
        String::from(LITELLM_SETTINGS),
        JsonValue::Object(section.into_iter().collect()),
    );
    Ok(config)
}

// LiteLLM's one guard: any failure that is not an HTTPException is a 500 with the error text as its detail
fn public_failure_message(message: String) -> AdminError {
    tracing::error!("Error making agent public: {message}");
    AdminError::PublicFailed { message }
}

// the same guard around a config read or write, which keeps the ConfigStateError as the failure's source
fn public_store_failure(error: ConfigStateError) -> AdminError {
    tracing::error!("Error making agent public: {error}");
    AdminError::PublicStoreFailed { source: error }
}

mod tests;
