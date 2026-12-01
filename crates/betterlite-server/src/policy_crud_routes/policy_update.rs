use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use betterlite_db::policy_persistence::PolicyStore;
use betterlite_db::policy_persistence::policy_update::update_policy_in_db;
use betterlite_policy::records::db::PolicyDBResponse;

use super::error::{PolicyCrudError, logged};
use super::request::decode_policy_update;
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState, Shared,
    caller_context, existing_policy,
};

pub(super) async fn update_policy<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    Path(policy_id): Path<String>,
    body: Bytes,
) -> Result<Json<PolicyDBResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let context = caller_context(caller)?;
    let request = decode_policy_update(&body)?;
    let Some(client) = state.database.as_deref() else {
        return Err(PolicyCrudError::NoDatabase);
    };
    let existing = existing_policy(client, &policy_id, "Error updating policy").await?;
    if existing.version_status != "draft" {
        return Err(PolicyCrudError::NotDraft);
    }
    let store = PolicyStore {
        client,
        registry: state.policies.as_ref(),
        now: state.now,
    };
    let updated_by = context.principal.user.as_ref().map(|user| user.id.as_str());
    let updated = update_policy_in_db(&store, &policy_id, &request, updated_by)
        .await
        .map_err(|error| logged("Error updating policy", PolicyCrudError::Policy(error)))?;
    Ok(Json(updated))
}
