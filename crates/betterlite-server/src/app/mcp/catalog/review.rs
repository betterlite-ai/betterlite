mod tests;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{ConnectInfo, OriginalUri, Request};
use axum::http::{StatusCode, request::Parts};
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp_stored_contracts::PinnedMCPTool;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_mcp::allowed_union::submitted::SubmittedServers as _;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::registry_reload::ports::ToolListError as ListFailure;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::server_admin::ports::McpRegistryAdmin as _;
use betterlite_server_mcp::mcp::submission_review::{
    self, CatalogFetchError, CatalogFetcher, ManagementTracing, RegistryReload, RegistryView,
    SubmissionReview, SubmitterCache,
};
use betterlite_server_mcp::mcp_toolsets_and_sessions::RequestParentSpan;
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::ManagementSpanHooks;
use opentelemetry::{Context, context::FutureExt as _};

use super::{Catalog, services};
use crate::api::mcp_rest_tools::catalog::fetch_pinnable_tool_catalog;
use crate::api::mcp_rest_tools::error::{ToolFetchError, ToolListError};
use crate::api::mcp_rest_tools::flow::ToolListRequest;
use crate::app::mcp::identity::access::registry::union;
use crate::app::mcp::rest::tools::list_state;
use crate::app::mcp::state::McpState;
use crate::app::mcp::toolsets::span_hooks::span_effects;
use crate::request_host::RequestHost;
use crate::state::ServerState;

pub(in crate::app::mcp) fn routes(state: &Arc<ServerState>, mcp: &Arc<McpState>) -> Router {
    let catalog = services(state, mcp);
    let sections = &state.config.sections;
    let effects = span_effects(state);
    submission_review::routes(SubmissionReview {
        database: state.shared.db.clone(),
        store: Arc::<Catalog>::clone(&catalog),
        registry: Arc::clone(&mcp.core.registry.servers),
        view: Arc::<Catalog>::clone(&catalog),
        mutator: Arc::<Catalog>::clone(&catalog),
        submitter_cache: Arc::<Catalog>::clone(&catalog),
        catalog,
        tracing: Arc::new(Tracing(effects.hooks)),
        otel_v2_enabled: effects.otel_v2_enabled,
        body_settings: sections.request_body.clone(),
        limits: ApiLimits::default(),
        clock: effects.clock,
        rules: mcp.core.payload.as_ref().clone(),
        required_fields: sections.mcp_required_fields.required_fields.clone(),
    })
    .route_layer(from_fn(with_parent))
}

#[async_trait]
impl RegistryView for Catalog {
    async fn server_by_id(&self, server_id: &str) -> Option<MCPServer> {
        let registry = self.mcp.core.registry.servers.read().await;
        registry.server_by_id(server_id, None).cloned()
    }
}

#[async_trait]
impl RegistryReload for Catalog {
    async fn update(&self, record: &McpServerTable) -> Result<(), MutationError> {
        self.state.shared.mcp_registry.update(record).await
    }
    async fn reload(&self) -> Result<(), MutationError> {
        self.state.shared.mcp_registry.reload().await
    }
}

#[async_trait]
impl SubmitterCache for Catalog {
    async fn invalidate_submitted(&self, user_id: Option<&str>) {
        let Ok(callers) = &self.mcp.identity.callers else {
            return;
        };
        let Ok(data) = callers.sources.snapshot().await else {
            tracing::warn!("MCP access sources unavailable for submission cache invalidation");
            return;
        };
        let models = data.models();
        let view = data.view(&models);
        union(&view).invalidate_submitted(user_id).await;
    }
}

#[async_trait]
impl CatalogFetcher for Catalog {
    async fn fetch_pinnable(
        &self,
        server: &MCPServer,
        request: &Parts,
        auth: &UserAPIKeyAuth,
    ) -> Result<BTreeMap<String, PinnedMCPTool>, CatalogFetchError> {
        let ports = self
            .tools
            .as_ref()
            .ok_or_else(|| CatalogFetchError::Failed {
                source: ListFailure::Failed("MCP discovery unavailable".to_owned()),
            })?;
        let state = list_state(Arc::clone(ports), Some(auth));
        let base_url = RequestHost::read(&request.uri, &request.headers).base_url("");
        let peer = request
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0.ip().to_string());
        let pairs: Vec<_> = request
            .headers
            .iter()
            .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()))
            .collect();
        let input = ToolListRequest {
            extensions: Some(&request.extensions),
            query: request.uri.query(),
            header_pairs: &pairs,
            peer: peer.as_deref(),
            base_url: Some(&base_url),
            request_path: request.uri.path(),
            original_path: request
                .extensions
                .get::<OriginalUri>()
                .map(|uri| uri.0.path()),
        };
        Box::pin(fetch_pinnable_tool_catalog(&state, server, input, auth))
            .await
            .map_err(fetch_failure)
    }
}

fn fetch_failure(error: ToolListError) -> CatalogFetchError {
    let source = match error {
        ToolListError::Access(RestAccessError::Http { status, detail }) => {
            let message = detail.to_string();
            return CatalogFetchError::Exception {
                status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                source: ListFailure::Failed(message.clone()),
                message,
            };
        }
        ToolListError::Serde(source) => ListFailure::Decode(source),
        ToolListError::Fetch(ToolFetchError::UpstreamAuth(source)) => {
            ListFailure::UpstreamAuth(source)
        }
        ToolListError::Fetch(ToolFetchError::Listed(_))
        | ToolListError::Access(RestAccessError::Port(_))
        | ToolListError::Filter(_)
        | ToolListError::AuthDecode(_)
        | ToolListError::Pinned(_) => ListFailure::Failed("MCP catalog fetch failed".to_owned()),
    };
    CatalogFetchError::Failed { source }
}

// A resolved key carries only a serializable marker. Keep the live parent on the request future.
async fn with_parent(request: Request, next: Next) -> Response {
    let extensions = request.extensions();
    let parent = extensions
        .get::<RequestParentSpan>()
        .cloned()
        .or_else(|| extensions.get::<LiveSpan>().cloned().map(RequestParentSpan));
    let Some(span) = parent else {
        return next.run(request).await;
    };
    next.run(request)
        .with_context(Context::current_with_value(span))
        .await
}

struct Tracing(Option<Arc<dyn ManagementSpanHooks>>);

#[async_trait]
impl ManagementTracing for Tracing {
    fn parent_span(&self, _auth: &UserAPIKeyAuth) -> Option<LiveSpan> {
        Context::current()
            .get::<RequestParentSpan>()
            .map(|span| span.0.clone())
    }
    async fn emit_success(&self, payload: &ManagementPayload, parent: Option<&LiveSpan>) {
        if let Some(hooks) = &self.0 {
            hooks.success(payload, parent).await;
        }
    }
    async fn emit_failure(&self, payload: &ManagementPayload, parent: Option<&LiveSpan>) {
        if let Some(hooks) = &self.0 {
            hooks.failure(payload, parent).await;
        }
    }
}
