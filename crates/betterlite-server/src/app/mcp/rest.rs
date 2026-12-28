mod preview;
pub mod tools;
use self::preview::PreviewFactory;
use super::state::McpState;
use crate::api::mcp_preview_routes::{self, PreviewState, runner::TemporaryRunner};
use crate::app::guardrails::routes::validation::public_errors;
use crate::state::ServerState;
use axum::Router;
use axum::middleware::map_response;
use betterlite_mcp::mcp_preview::timeouts::Timeouts;
use betterlite_server_mcp::mcp::preview_staging::openapi::OpenApiLoader;
use std::sync::Arc;

pub(super) fn router(mcp: &Arc<McpState>, state: &Arc<ServerState>) -> Router {
    // Bootstrap reports a failed upstream build before the server can accept requests.
    let Ok(upstream) = &mcp.upstream else {
        return Router::new();
    };
    let registry = &mcp.core.registry;
    let runner = TemporaryRunner {
        factory: PreviewFactory {
            upstream: Arc::clone(upstream),
            registry: Arc::clone(registry),
        },
        timeouts: Timeouts {
            client: upstream.clients.settings.timeout,
            listing: upstream.listing.timeout,
        },
    };
    mcp_preview_routes::router(PreviewState {
        registry: Arc::clone(&registry.servers),
        stdio: mcp.core.payload.stdio.clone(),
        runner: Arc::new(runner),
        specs: Arc::new(OpenApiLoader {
            fetcher: registry.parts.spec_fetcher.clone(),
            client: state.shared.http.clone(),
        }),
    })
    .route_layer(map_response(public_errors))
    .merge(tools::Ports::build(mcp, state, upstream).map_or_else(Router::new, tools::router))
}
