use std::sync::PoisonError;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::Uri;
use betterlite_policy::context::PolicyMatchContext;
use betterlite_policy::inspection::resolve::resolve_context;
use betterlite_policy::records::resolution::PolicyResolveResponse;
use betterlite_policy::validation::lookup::GuardrailRegistry;

use crate::policy_inspect_routes::PolicyInspectState;
use crate::policy_inspect_routes::error::{PolicyInspectError, QueryFailure};
use crate::policy_inspect_routes::request::decode_resolve_request;
use betterlite_server_base::model_query::read_query;

// LiteLLM's resolve route is not wrapped by the management decorator
pub(super) async fn resolve_policies<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    uri: Uri,
    body: Bytes,
) -> Result<Json<PolicyResolveResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    let request = decode_resolve_request(&body)?;
    let (_, [force_sync]) = read_query(uri.query(), ["force_sync"])
        .map_err(|error| PolicyInspectError::Query(QueryFailure(error)))?;
    let Some(sync) = state.sync.as_ref() else {
        return Err(PolicyInspectError::DbNotConnected);
    };
    if force_sync {
        if let Err(error) = sync.sync_policies().await {
            tracing::error!("Error resolving policies: {error}");
            return Err(PolicyInspectError::Sync(error));
        }
        if let Err(error) = sync.sync_attachments().await {
            tracing::error!("Error resolving policies: {error}");
            return Err(PolicyInspectError::Sync(error));
        }
    }
    let context = PolicyMatchContext {
        team_alias: request.team_alias,
        key_alias: request.key_alias,
        model: request.model,
        tags: request.tags,
    };
    let policies = state
        .policies
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let attachments = state
        .attachments
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Ok(Json(resolve_context(&context, &policies, &attachments)))
}
