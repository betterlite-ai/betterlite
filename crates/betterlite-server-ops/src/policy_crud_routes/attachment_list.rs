use std::sync::PoisonError;

use axum::Json;
use axum::extract::State;
use betterlite_policy::records::attachment::PolicyAttachmentListResponse;

use super::attachment_routes::database_attachments;
use super::config_view::config_attachment_response;
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, Shared, caller_context,
};

pub(super) async fn list_attachments<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
) -> Result<Json<PolicyAttachmentListResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let _context = caller_context::<Client>(caller)?;
    let mut attachments = match state.database.as_deref() {
        Some(client) => database_attachments(client, state.attachments.as_ref(), state.now).await?,
        None => Vec::new(),
    };
    let registry = state
        .attachments
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for (index, attachment) in registry.config_attachments.iter().enumerate() {
        attachments.push(config_attachment_response(index, attachment));
    }
    // significant_drop_tightening cannot see that the loop needs the guard
    drop(registry);
    let total_count = i64::try_from(attachments.len()).unwrap_or(i64::MAX);
    Ok(Json(PolicyAttachmentListResponse {
        attachments,
        total_count,
    }))
}
