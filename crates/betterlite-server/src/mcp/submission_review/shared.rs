use std::future::Future;
use std::pin::Pin;

use axum::Extension;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::mcp::admin_credential_view::redact_mcp_credentials;
use crate::mcp::management_access::get_prisma_client_or_throw;

use super::{ReviewError, SubmissionReview};

// B865's wrapper around one handler: these routes send no alert and no span, and evict no cached key
pub(super) fn manage<'handler, R, Call, Fut>(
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
        let limits = ApiLimits::default();
        let body_settings = RequestBodySettings::default();
        let effects = NoEffects;
        let deps = no_effect_deps(&body_settings, &limits, &effects, &auth);
        let call = ManagementCall {
            function_name,
            request_kwargs: JsonObject::new(),
            data: None,
            user_api_key_dict: source_key.as_ref(),
            parent_otel_span: None,
            http_request: None,
        };
        let body_auth = auth.clone();
        // the wrapper future is past clippy's 16 KiB limit, so it lives on the heap here
        let wrapped =
            management_endpoint_wrapper::<R, ReviewError, _, NoEffects, NoEffects, NoEffects>(
                call,
                deps,
                async move {
                    body(body_auth).await.map_err(|error| {
                        let exception = error.facts();
                        ManagementFailure { exception, error }
                    })
                },
            );
        Box::pin(wrapped).await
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
    redact_mcp_credentials(server, &registry, public_ids).map_err(ReviewError::Redaction)
}
