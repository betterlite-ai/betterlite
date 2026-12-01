use axum::Json;
use axum::extract::{Path, State};
use betterlite_db::policy_persistence::attachment_deletion::delete_attachment_from_db;
use betterlite_db::policy_persistence::{AttachmentStore, Deletion};

use super::attachment_routes::existing_attachment;
use super::error::{PolicyCrudError, logged};
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState, Shared,
    caller_context,
};

pub(super) async fn delete_attachment<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    Path(attachment_id): Path<String>,
) -> Result<Json<Deletion>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let _context = caller_context(caller)?;
    let Some(client) = state.database.as_deref() else {
        return Err(PolicyCrudError::NoDatabase);
    };
    let store = AttachmentStore {
        client,
        registry: state.attachments.as_ref(),
        now: state.now,
    };
    existing_attachment(&store, &attachment_id, "Error deleting policy attachment").await?;
    let deleted = delete_attachment_from_db(&store, &attachment_id)
        .await
        .map_err(|error| {
            logged(
                "Error deleting policy attachment",
                PolicyCrudError::Attachment(error),
            )
        })?;
    Ok(Json(deleted))
}
