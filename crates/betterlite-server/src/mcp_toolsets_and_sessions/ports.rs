use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_toolset_storage::{
    MCPToolset, MCPToolsetStorageError, NewMCPToolsetRequest, ToolsetLookup,
    UpdateMCPToolsetRequest,
};
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;

use crate::management_payload::otel_span::ManagementSpanTransport;

use super::models::{MCPGatewaySessionsResponse, SessionsTerminateResponse};

// toolset_db.py's five calls, boxed so the routes run over a fake in tests and over the MCPToolsetRepository in production
#[async_trait]
pub(crate) trait McpToolsetStore: Send + Sync {
    async fn create(
        &self,
        data: &NewMCPToolsetRequest,
        touched_by: &str,
    ) -> Result<MCPToolset, MCPToolsetStorageError>;

    async fn list(&self, toolset_ids: Option<&[String]>) -> Vec<MCPToolset>;

    async fn get(&self, toolset_id: &str) -> ToolsetLookup;

    async fn update(
        &self,
        data: &UpdateMCPToolsetRequest,
        touched_by: &str,
    ) -> Result<Option<MCPToolset>, MCPToolsetStorageError>;

    async fn delete(&self, toolset_id: &str) -> ToolsetLookup;
}

// the manager's invalidate_toolset_cache: None clears every entry after a create, Some(id) that toolset's after an update or a delete
pub(crate) trait ToolsetCacheInvalidator: Send + Sync {
    fn invalidate(&self, toolset_id: Option<&str>);
}

// B4672's granted_toolset_ids: the toolsets the caller's key and its inherited grants allow
#[async_trait]
pub(crate) trait GrantedToolsetIds: Send + Sync {
    async fn granted_toolset_ids(&self, auth: &UserAPIKeyAuth) -> BTreeSet<String>;
}

// get_mcp_gateway_sessions_report: this worker's live stateful gateway sessions
pub(crate) trait SessionReport: Send + Sync {
    fn report(&self) -> MCPGatewaySessionsResponse;
}

// terminate_mcp_gateway_sessions: close every live session matching the selectors
#[async_trait]
pub(crate) trait SessionTermination: Send + Sync {
    async fn terminate(
        &self,
        session_id_prefix: Option<&str>,
        user_id: Option<&str>,
    ) -> SessionsTerminateResponse;
}

// Which of LiteLLM's two management span hooks the configured logger ran
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SpanHookKind {
    Success,
    Failure,
}

// The configured management span logger; B8701 and B9950 implement record, and the logging hooks cannot fail
#[async_trait]
pub(crate) trait ManagementSpanHooks: Send + Sync {
    async fn record(
        &self,
        kind: SpanHookKind,
        payload: &ManagementPayload,
        parent: Option<&LiveSpan>,
    ) -> Result<(), Infallible>;

    async fn success(
        &self,
        payload: &ManagementPayload,
        parent: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        self.record(SpanHookKind::Success, payload, parent).await
    }

    async fn failure(
        &self,
        payload: &ManagementPayload,
        parent: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        self.record(SpanHookKind::Failure, payload, parent).await
    }
}

// One injected hook pair as B865's span transport; the wrapper builds one only when hooks are configured
pub(crate) struct InjectedSpan {
    hooks: Arc<dyn ManagementSpanHooks>,
}

impl From<Arc<dyn ManagementSpanHooks>> for InjectedSpan {
    fn from(hooks: Arc<dyn ManagementSpanHooks>) -> Self {
        Self { hooks }
    }
}

#[async_trait]
impl ManagementSpanTransport for InjectedSpan {
    type Error = Infallible;

    async fn success_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        self.hooks.success(payload, parent_otel_span).await
    }

    async fn failure_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        self.hooks.failure(payload, parent_otel_span).await
    }
}
