use axum::Json;
use axum::extract::{Path, State};
use betterlite_db::policy_persistence::policy_deletion::delete_policy_from_db;
use betterlite_db::policy_persistence::{Deletion, PolicyStore};

use super::error::{PolicyCrudError, logged};
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState, Shared,
    caller_context, existing_policy,
};

pub(super) async fn delete_policy<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    Path(policy_id): Path<String>,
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
    existing_policy(client, &policy_id, "Error deleting policy").await?;
    let store = PolicyStore {
        client,
        registry: state.policies.as_ref(),
        now: state.now,
    };
    let deleted = delete_policy_from_db(&store, &policy_id)
        .await
        .map_err(|error| logged("Error deleting policy", PolicyCrudError::Policy(error)))?;
    Ok(Json(deleted))
}
