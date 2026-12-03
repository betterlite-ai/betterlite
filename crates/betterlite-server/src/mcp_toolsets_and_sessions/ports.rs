use std::collections::BTreeSet;
use std::error::Error as StdError;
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

// The configured management span logger's success and failure hooks; B8701 and B9950 inject them here
#[async_trait]
pub(crate) trait ManagementSpanHooks: Send + Sync {
    async fn success(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), SpanHookError>;

    async fn failure(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), SpanHookError>;
}

// A hook failure is logged at debug and never fails the request, like LiteLLM's non-blocking except
#[derive(Debug, thiserror::Error)]
#[error("the management span hook failed")]
pub(crate) struct SpanHookError(#[source] pub(crate) Box<dyn StdError + Send + Sync>);

// One injected hook pair as B865's span transport; with no hooks configured nothing is sent
pub(crate) struct InjectedSpan {
    hooks: Option<Arc<dyn ManagementSpanHooks>>,
}

impl InjectedSpan {
    pub(crate) fn new(hooks: Option<Arc<dyn ManagementSpanHooks>>) -> Self {
        Self { hooks }
    }
}

#[async_trait]
impl ManagementSpanTransport for InjectedSpan {
    type Error = SpanHookError;

    async fn success_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Self::Error> {
        match self.hooks.as_ref() {
            Some(hooks) => hooks.success(payload, parent_otel_span).await,
            None => Ok(()),
        }
    }

    async fn failure_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Self::Error> {
        match self.hooks.as_ref() {
            Some(hooks) => hooks.failure(payload, parent_otel_span).await,
            None => Ok(()),
        }
    }
}
