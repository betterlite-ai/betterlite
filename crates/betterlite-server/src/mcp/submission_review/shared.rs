use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Extension;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper,
};
use crate::management_payload::otel_span::{ManagementSpanDeps, ManagementSpanTransport};
use crate::mcp::admin_credential_view::redact_mcp_credentials;
use crate::mcp::management_access::get_prisma_client_or_throw;

use super::{ManagementTracing, ReviewError, SubmissionReview};

// B110's hooks behind this module's port, so the wrapper sees one sized transport type
struct SpanTransport(Arc<dyn ManagementTracing>);

// which port hook the adapter forwards to; ManagementSpanTransport splits them into two methods
#[derive(Clone, Copy)]
enum Hook {
    Success,
    Failure,
}

impl SpanTransport {
    async fn emit(
        &self,
        hook: Hook,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        match hook {
            Hook::Success => self.0.emit_success(payload, parent_otel_span).await,
            Hook::Failure => self.0.emit_failure(payload, parent_otel_span).await,
        }
        Ok(())
    }
}

#[async_trait]
impl ManagementSpanTransport for SpanTransport {
    type Error = Infallible;

    async fn success_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Self::Error> {
        self.emit(Hook::Success, payload, parent_otel_span).await
    }

    async fn failure_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Self::Error> {
        self.emit(Hook::Failure, payload, parent_otel_span).await
    }
}

// B865's wrapper around one handler: these routes send no alert and evict no cached key
pub(super) fn manage<'handler, R, Call, Fut>(
    state: &'handler SubmissionReview,
    caller: Option<Extension<AuthContext>>,
    function_name: &'static str,
    body: Call,
) -> Pin<Box<dyn Future<Output = Result<R, ReviewError>> + Send + 'handler>>
where
    R: Serialize + Send + Sync + 'handler,
    Call: FnOnce(UserAPIKeyAuth) -> Fut + Send + 'handler,
    Fut: Future<Output = Result<R, ReviewError>> + Send + 'handler,
{
    Box::pin(async move {
        let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
        let auth =
            default_management_auth(source_key.as_ref()).map_err(ReviewError::DefaultAuth)?;
        let parent_otel_span = source_key
            .as_ref()
            .and_then(|key| state.tracing.parent_span(key));
        let transport = SpanTransport(Arc::clone(&state.tracing));
        let effects = NoEffects;
        let deps = ManagementDeps {
            alert: Option::<&NoEffects>::None,
            span: ManagementSpanDeps {
                transport: Some(&transport),
                otel_v2_enabled: state.otel_v2_enabled,
                body_settings: &state.body_settings,
                limits: &state.limits,
            },
            cache: &effects,
            default_auth: &auth,
            clock: Arc::clone(&state.clock),
        };
        let call = ManagementCall {
            function_name,
            request_kwargs: JsonObject::new(),
            data: None,
            user_api_key_dict: source_key.as_ref(),
            parent_otel_span: parent_otel_span.as_ref(),
            http_request: None,
        };
        let body_auth = auth.clone();
        // the wrapper future is past clippy's 16 KiB limit, so it lives on the heap here
        let wrapped: Pin<Box<dyn Future<Output = Result<R, ReviewError>> + Send + '_>> =
            Box::pin(management_endpoint_wrapper(call, deps, async move {
                body(body_auth).await.map_err(|error| {
                    let exception = error.facts();
                    ManagementFailure { exception, error }
                })
            }));
        wrapped.await
    })
}

// LiteLLM's get_prisma_client_or_throw: the handle is only checked for presence, the store owns the reads
pub(super) fn require_database(
    database: Option<&PostgresStore>,
    message: &str,
) -> Result<(), ReviewError> {
    get_prisma_client_or_throw(database, message)?;
    Ok(())
}

// The response row: B10134's redaction over the registry and its live public list under one guard
pub(super) async fn redacted_row(
    state: &SubmissionReview,
    server: &McpServerTable,
) -> Result<McpServerTable, ReviewError> {
    let registry = state.registry.read().await;
    let public_ids = registry.public_mcp_servers();
    let redacted = redact_mcp_credentials(server, &registry, public_ids);
    drop(registry);
    redacted.map_err(ReviewError::Redaction)
}
