use axum::Json;
use axum::extract::{Path, State};
use betterlite_db::policy_persistence::AttachmentStore;
use betterlite_policy::records::attachment::PolicyAttachmentDBResponse;

use super::attachment_routes::existing_attachment;
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState, Shared,
    caller_context, client_of,
};

pub(super) async fn get_attachment<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    Path(attachment_id): Path<String>,
) -> Result<Json<PolicyAttachmentDBResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let _context = caller_context(caller)?;
    let client = client_of(&state)?;
    let store = AttachmentStore {
        client,
        registry: state.attachments.as_ref(),
        now: state.now,
    };
    let attachment =
        existing_attachment(&store, &attachment_id, "Error getting policy attachment").await?;
    Ok(Json(attachment))
}
