use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};

use axum::Json;
use axum::Router as AxumRouter;
use axum::extract::{Extension, Query, State};
use axum::routing::get;
use betterlite_db::policy_persistence::PolicyStore;
use betterlite_db::policy_persistence::policy_list::get_all_policies_from_db;
use betterlite_policy::records::db::{PolicyDBResponse, PolicyListDBResponse};
use betterlite_policy::registry::PolicyRegistry;
use serde::Deserialize;

use super::config_view::config_policy_response;
use super::error::{PolicyCrudError, logged};
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState, Shared,
};

#[derive(Debug, Deserialize)]
struct PolicyListQuery {
    #[serde(default)]
    version_status: Option<String>,
}

pub(super) fn policy_list_router<Client, Guardrails, Database, Router>()
-> AxumRouter<Arc<PolicyCrudState<Client, Guardrails, Database, Router>>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    AxumRouter::new().route(
        "/policies/list",
        get(list_policies::<Client, Guardrails, Database, Router>),
    )
}

async fn list_policies<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    Query(query): Query<PolicyListQuery>,
) -> Result<Json<PolicyListDBResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let Some(Extension(_context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
    let mut policies = match state.database.as_deref() {
        Some(client) => {
            let store = PolicyStore {
                client,
                registry: state.policies.as_ref(),
                now: state.now,
            };
            get_all_policies_from_db(&store, query.version_status.as_deref())
                .await
                .map_err(|error| logged("Error listing policies", PolicyCrudError::Policy(error)))?
        }
        None => Vec::new(),
    };
    if matches!(query.version_status.as_deref(), None | Some("production")) {
        let registry = state
            .policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        append_config_rows::<Client>(&mut policies, &registry)?;
    }
    let total_count = i64::try_from(policies.len()).unwrap_or(i64::MAX);
    Ok(Json(PolicyListDBResponse {
        policies,
        total_count,
    }))
}

fn append_config_rows<Client>(
    policies: &mut Vec<PolicyDBResponse>,
    registry: &PolicyRegistry,
) -> Result<(), CrudError<Client>>
where
    Client: PolicyCrudClient,
{
    let hidden: BTreeSet<String> = policies
        .iter()
        .filter(|policy| policy.version_status == "production")
        .map(|policy| policy.policy_name.clone())
        .collect();
    for (name, policy) in &registry.config_policies {
        if hidden.contains(name.as_str()) {
            continue;
        }
        let row = config_policy_response(name, policy)
            .map_err(|error| logged("Error listing policies", PolicyCrudError::Config(error)))?;
        policies.push(row);
    }
    Ok(())
}
