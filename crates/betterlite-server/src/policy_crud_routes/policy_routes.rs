use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::routing::{get, post};
use betterlite_db::policy_persistence::policy_creation::add_policy_to_db;
use betterlite_db::policy_persistence::policy_deletion::delete_policy_from_db;
use betterlite_db::policy_persistence::policy_resolve::resolve_guardrails_from_db;
use betterlite_db::policy_persistence::policy_update::update_policy_in_db;
use betterlite_db::policy_persistence::{Deletion, PolicyStore};
use betterlite_policy::lookup::get_policy_by_id_from_db;
use betterlite_policy::records::db::PolicyDBResponse;
use serde::Serialize;

use super::error::{PolicyCrudError, logged};
use super::request::{decode_policy_create, decode_policy_update};
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState, Shared,
};

#[derive(Serialize)]
struct ResolvedGuardrails {
    policy_id: String,
    policy_name: String,
    resolved_guardrails: Vec<String>,
}

pub(super) fn policy_router<Client, Guardrails, Database, Router>()
-> Router<Arc<PolicyCrudState<Client, Guardrails, Database, Router>>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    Router::new()
        .route(
            "/policies",
            post(create_policy::<Client, Guardrails, Database, Router>),
        )
        .route(
            "/policies/{policy_id}",
            get(get_policy::<Client, Guardrails, Database, Router>)
                .put(update_policy::<Client, Guardrails, Database, Router>)
                .delete(delete_policy::<Client, Guardrails, Database, Router>),
        )
        .route(
            "/policies/{policy_id}/resolved-guardrails",
            get(resolved_guardrails::<Client, Guardrails, Database, Router>),
        )
}

async fn existing_policy<Client>(
    client: &Client,
    policy_id: &str,
    context: &str,
) -> Result<PolicyDBResponse, CrudError<Client>>
where
    Client: PolicyCrudClient,
{
    get_policy_by_id_from_db(policy_id, client)
        .await
        .map_err(|error| logged(context, PolicyCrudError::Lookup(error)))?
        .ok_or_else(|| PolicyCrudError::PolicyNotFound {
            policy_id: policy_id.to_owned(),
        })
}

async fn create_policy<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    body: Bytes,
) -> Result<Json<PolicyDBResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let Some(Extension(context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
    let request = decode_policy_create(&body)?;
    let Some(client) = state.database.as_deref() else {
        return Err(PolicyCrudError::NoDatabase);
    };
    let store = PolicyStore {
        client,
        registry: state.policies.as_ref(),
        now: state.now,
    };
    let created_by = context.principal.user.as_ref().map(|user| user.id.as_str());
    match add_policy_to_db(&store, &request, created_by).await {
        Ok(created) => Ok(Json(created)),
        Err(error) => {
            let failure = logged("Error creating policy", PolicyCrudError::Policy(error));
            if failure
                .to_string()
                .to_lowercase()
                .contains("unique constraint")
            {
                return Err(PolicyCrudError::PolicyNameExists {
                    policy_name: request.policy_name,
                });
            }
            Err(failure)
        }
    }
}

async fn get_policy<Client, Guardrails, Database, Router>(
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
    let Some(Extension(_context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
    let Some(client) = state.database.as_deref() else {
        return Err(PolicyCrudError::NoDatabase);
    };
    let policy = existing_policy(client, &policy_id, "Error getting policy").await?;
    Ok(Json(policy))
}

async fn update_policy<Client, Guardrails, Database, Router>(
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
    let Some(Extension(context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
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

async fn delete_policy<Client, Guardrails, Database, Router>(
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
    let Some(Extension(_context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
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

async fn resolved_guardrails<Client, Guardrails, Database, Router>(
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
    let Some(Extension(_context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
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
        resolved_guardrails: resolved,
    }))
}
