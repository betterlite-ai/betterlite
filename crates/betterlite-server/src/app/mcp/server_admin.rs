mod config;
pub mod public_servers;
mod store;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest as _, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sso_identity_bridge::load_bridge_settings;
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::json_body::BodyError;
use betterlite_server_mcp::mcp::server_admin::{ServerAdmin, routes as admin_routes};
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use serde::Deserialize;
use serde::de::IgnoredAny;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use self::config::ProxyConfig;
use self::public_servers::RegistryPublicServers;
use self::store::Store;
use super::state::McpState;
use crate::error_body::json_error;
use crate::state::shared::Shared;

pub(crate) fn is_admin_write(pattern: &str, method: &str) -> bool {
    matches!(
        (pattern, method),
        ("/v1/mcp/server", "POST" | "PUT")
            | ("/v1/mcp/server/import" | "/v1/mcp/make_public", "POST")
            | ("/v1/mcp/server/{server_id}", "DELETE")
    )
}

// Key auth buffers the upload before the handler's timeout layer can run.
pub(crate) async fn with_auth_deadline(request: Request, next: Next) -> Response {
    match timeout(Duration::from_secs(30), next.run(request)).await {
        Ok(response) => response,
        Err(_) => json_error(
            StatusCode::REQUEST_TIMEOUT,
            "request timed out",
            "invalid_request_error",
            "408",
        ),
    }
}

pub(super) fn routes(shared: &Shared, mcp: &McpState) -> Router {
    let registry = &shared.mcp_registry;
    let store = Arc::new(Store {
        credentials: Arc::clone(&mcp.tokens.credentials),
        caches: Arc::clone(&mcp.tokens.caches),
        publish: redis_config_change_publisher(shared.redis.usage.clone()),
    });
    admin_routes(ServerAdmin {
        database: shared.db.clone(),
        store: Arc::<Store>::clone(&store),
        registry: Arc::clone(&registry.servers),
        mutator: Arc::<McpRegistry>::clone(registry),
        rules: mcp.core.payload.as_ref().clone(),
        sso: load_bridge_settings(&shared.environment),
        tokens: store,
        config: Arc::new(ProxyConfig {
            proxy: Arc::clone(&shared.proxy_config),
            live: Arc::clone(&shared.config_sync.live_config),
            overlay: Arc::clone(&shared.config_sync.config_overlay),
            database: shared.general_settings.state.database.clone(),
        }),
        public_servers: Arc::new(RegistryPublicServers {
            registry: Arc::clone(&registry.servers),
        }),
    })
    .route_layer(from_fn_with_state(Arc::new(Semaphore::new(1)), guard_write))
}

async fn guard_write(
    State(writer): State<Arc<Semaphore>>,
    request: Request,
    next: Next,
) -> Response {
    match (request.method().as_str(), request.uri().path()) {
        ("POST", "/v1/mcp/make_public") => {
            // ConfigStore returns a plain map, so keep the reload, save and registry update in one writer turn.
            let Ok(_permit) = writer.acquire().await else {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            next.run(request).await
        }
        ("PUT", "/v1/mcp/server") => check_update_fields(request, next).await,
        _ => next.run(request).await,
    }
}

#[derive(Deserialize)]
struct UpdateFields {
    #[serde(flatten)]
    _model: UpdateMCPServerRequest,
    #[serde(flatten)]
    extra: BTreeMap<String, IgnoredAny>,
}

// The handler maps every store error to a generic 500, so name unsupported fields at the body boundary.
async fn check_update_fields(request: Request, next: Next) -> Response {
    let (parts, bytes) = match <(Parts, Bytes)>::from_request(request, &()).await {
        Ok(buffered) => buffered,
        Err(response) => return response,
    };
    if let Ok(fields) = serde_json::from_slice::<UpdateFields>(&bytes)
        && let Some(field) = fields.extra.keys().next()
    {
        return BodyError::value_error(
            &["body", field],
            format!("Unsupported MCP server update field: {field}"),
        )
        .into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}
