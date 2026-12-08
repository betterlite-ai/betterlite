use std::error::Error;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use betterlite_db::policy_persistence::PolicyStore;
use betterlite_db::policy_persistence::policy_creation::add_policy_to_db;
use betterlite_policy::records::db::PolicyDBResponse;

use super::error::{PolicyCrudError, logged};
use super::request::decode_policy_create;
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, Shared, caller_context,
};

const MAX_CHAIN_LINKS: usize = 32;

pub(super) async fn create_policy<Client, Guardrails, Database, Router>(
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
    let context = caller_context::<Client>(caller)?;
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
            // the driver's Display is "db error"; the constraint text is in its source chain
            let mut source: Option<&(dyn Error + 'static)> = Some(&failure);
            for _ in 0..MAX_CHAIN_LINKS {
                let Some(current) = source else {
                    break;
                };
                if current
                    .to_string()
                    .to_lowercase()
                    .contains("unique constraint")
                {
                    return Err(PolicyCrudError::PolicyNameExists {
                        policy_name: request.policy_name,
                    });
                }
                source = current.source();
            }
            Err(failure)
        }
    }
}
