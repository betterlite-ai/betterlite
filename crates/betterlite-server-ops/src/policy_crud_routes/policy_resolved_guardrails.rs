use axum::Json;
use axum::extract::{Path, State};
use betterlite_db::policy_persistence::PolicyStore;
use betterlite_db::policy_persistence::policy_resolve::resolve_guardrails_from_db;
use serde::Serialize;

use super::error::{PolicyCrudError, logged};
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, Shared, caller_context,
    existing_policy,
};

#[derive(Serialize)]
pub(super) struct ResolvedGuardrails {
    policy_id: String,
    policy_name: String,
    #[serde(rename = "resolved_guardrails")]
    guardrails: Vec<String>,
}

pub(super) async fn resolved_guardrails<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    Path(policy_id): Path<String>,
) -> Result<Json<ResolvedGuardrails>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let _context = caller_context::<Client>(caller)?;
    let Some(client) = state.database.as_deref() else {
        return Err(PolicyCrudError::NoDatabase);
    };
    let policy = existing_policy(client, &policy_id, "Error resolving guardrails").await?;
    let store = PolicyStore {
        client,
        registry: state.policies.as_ref(),
        now: state.now,
    };
    let resolved = resolve_guardrails_from_db(&store, &policy.policy_name)
        .await
        .map_err(|error| logged("Error resolving guardrails", PolicyCrudError::Policy(error)))?;
    Ok(Json(ResolvedGuardrails {
        policy_id: policy.policy_id,
        policy_name: policy.policy_name,
        guardrails: resolved,
    }))
}
