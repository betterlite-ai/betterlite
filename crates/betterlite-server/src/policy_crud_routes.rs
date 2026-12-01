pub mod config_view;
pub mod error;
pub mod request;
pub mod routes;

mod attachment_create;
mod attachment_delete;
mod attachment_get;
mod attachment_list;
mod attachment_routes;
mod policy_create;
mod policy_delete;
mod policy_get;
mod policy_list;
mod policy_resolved_guardrails;
mod policy_routes;
mod policy_update;
mod tests;

use std::sync::{Arc, Mutex};

use axum::extract::{Extension, State};
use betterlite_db::policy_persistence::attachment_row::AttachmentTableSource;
use betterlite_db::policy_persistence::{AttachmentFailure, PolicyFailure};
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::lookup::get_policy_by_id_from_db;
use betterlite_policy::records::db::PolicyDBResponse;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::row_adapter::PolicyTableSource;
use betterlite_policy::validation::PolicyValidator;
use betterlite_policy::validation::lookup::{AliasDatabase, ModelRouter};
use chrono::{DateTime, Utc};

use self::error::{PolicyCrudError, logged};
use self::routes::Caller;
use crate::auth::auth_identity::AuthContext;

// LiteLLM's four module globals become these fields: the Prisma client as an Option, the two registries and the validator
pub struct PolicyCrudState<Client, Guardrails, Database, Router> {
    pub database: Option<Arc<Client>>,
    pub policies: Arc<Mutex<PolicyRegistry>>,
    pub attachments: Arc<Mutex<AttachmentRegistry>>,
    pub validator: PolicyValidator<Guardrails, Database, Router>,
    pub now: fn() -> DateTime<Utc>,
}

pub trait PolicyCrudClient: PolicyTableSource + AttachmentTableSource + 'static {}
impl<T> PolicyCrudClient for T where T: PolicyTableSource + AttachmentTableSource + 'static {}

pub trait PolicyCrudDatabase: AliasDatabase + Send + Sync + 'static {}
impl<T> PolicyCrudDatabase for T where T: AliasDatabase + Send + Sync + 'static {}

pub trait PolicyCrudRouter: ModelRouter + Send + Sync + 'static {}
impl<T> PolicyCrudRouter for T where T: ModelRouter + Send + Sync + 'static {}

pub type CrudError<Client> = PolicyCrudError<PolicyFailure<Client>, AttachmentFailure<Client>>;

pub type Shared<Client, Guardrails, Database, Router> =
    State<Arc<PolicyCrudState<Client, Guardrails, Database, Router>>>;

fn caller_context<Client>(caller: Caller) -> Result<AuthContext, CrudError<Client>>
where
    Client: PolicyCrudClient,
{
    let Some(Extension(context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
    Ok(context)
}

fn client_of<'a, Client, Guardrails, Database, Router>(
    state: &'a PolicyCrudState<Client, Guardrails, Database, Router>,
) -> Result<&'a Client, CrudError<Client>>
where
    Client: PolicyCrudClient,
{
    state.database.as_deref().ok_or(PolicyCrudError::NoDatabase)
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
