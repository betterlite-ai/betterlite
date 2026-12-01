use axum::Json;
use axum::extract::{Path, State};
use betterlite_policy::records::db::PolicyDBResponse;

use super::error::PolicyCrudError;
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState, Shared,
    caller_context, existing_policy,
};

pub(super) async fn get_policy<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    Path(policy_id): Path<String>,
) -> Result<Json<PolicyDBResponse>, CrudError<Client>>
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
    let policy = existing_policy(client, &policy_id, "Error getting policy").await?;
    Ok(Json(policy))
}
