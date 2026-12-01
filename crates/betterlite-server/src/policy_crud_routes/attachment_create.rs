use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use betterlite_db::policy_persistence::AttachmentStore;
use betterlite_db::policy_persistence::attachment_creation::add_attachment_to_db;
use betterlite_policy::records::attachment::PolicyAttachmentDBResponse;

use super::attachment_routes::{ensure_production_policy, validate_scope};
use super::error::{PolicyCrudError, logged};
use super::request::decode_attachment_create;
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState, Shared,
    caller_context,
};

pub(super) async fn create_attachment<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    body: Bytes,
) -> Result<Json<PolicyAttachmentDBResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let context = caller_context(caller)?;
    let request = decode_attachment_create(&body)?;
    let Some(client) = state.database.as_deref() else {
        return Err(PolicyCrudError::NoDatabase);
    };
    ensure_production_policy(
        client,
        state.policies.as_ref(),
        state.now,
        &request.policy_name,
    )
    .await?;
    validate_scope(&state.validator, &request)
        .await
        .map_err(|error| PolicyCrudError::InvalidScope {
            message: error.to_string(),
        })?;
    let store = AttachmentStore {
        client,
        registry: state.attachments.as_ref(),
        now: state.now,
    };
    let created_by = context.principal.user.as_ref().map(|user| user.id.as_str());
    let created = add_attachment_to_db(&store, &request, created_by)
        .await
        .map_err(|error| {
            logged(
                "Error creating policy attachment",
                PolicyCrudError::Attachment(error),
            )
        })?;
    Ok(Json(created))
}
