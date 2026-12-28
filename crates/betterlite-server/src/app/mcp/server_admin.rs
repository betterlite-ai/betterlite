mod config;
pub mod public_servers;
mod store;
mod tests;
pub mod update;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::{Router, http::StatusCode};
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::sso_identity_bridge::load_bridge_settings;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::Algorithm;
use betterlite_server_mcp::mcp::server_admin::{ServerAdmin, routes as admin_routes};
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use tokio::{sync::Semaphore, time::timeout};

use self::config::ProxyConfig;
use self::public_servers::RegistryPublicServers;
use self::store::Store;
use self::update::check_update_fields;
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

// The deadline starts here because key auth buffers the upload before dispatch.
pub(crate) async fn with_auth_deadline(request: Request, next: Next) -> Response {
    timeout(Duration::from_secs(30), next.run(request))
        .await
        .unwrap_or_else(|_| {
            json_error(
                StatusCode::REQUEST_TIMEOUT,
                "request timed out",
                "invalid_request_error",
                "408",
            )
        })
}

pub(super) fn routes(shared: &Shared, mcp: &McpState) -> Router {
    let registry = &shared.mcp_registry;
    let store = Arc::new(Store {
        credentials: Arc::clone(&mcp.tokens.credentials),
        caches: Arc::clone(&mcp.tokens.caches),
        publish: redis_config_change_publisher(shared.redis.usage.clone()),
    });
    let guard = WriteGuard {
        writer: Arc::new(Semaphore::new(1)),
        rules: Arc::clone(&mcp.core.payload),
        algorithm: mcp.tokens.credentials.cipher.settings.algorithm,
    };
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
    .route_layer(from_fn_with_state(guard, guard_write))
}

#[derive(Clone)]
struct WriteGuard {
    writer: Arc<Semaphore>,
    rules: Arc<PayloadRules>,
    algorithm: Algorithm,
}

async fn guard_write(State(guard): State<WriteGuard>, request: Request, next: Next) -> Response {
    match (request.method().as_str(), request.uri().path()) {
        ("POST", "/v1/mcp/make_public") => {
            // ConfigStore returns a plain map, so keep the reload, save and registry update in one writer turn.
            let Ok(_permit) = guard.writer.acquire().await else {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            next.run(request).await
        }
        ("PUT", "/v1/mcp/server") => {
            check_update_fields(request, next, &guard.rules.stdio, guard.algorithm).await
        }
        _ => next.run(request).await,
    }
}
