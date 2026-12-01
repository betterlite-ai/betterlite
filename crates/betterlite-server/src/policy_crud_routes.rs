pub mod config_view;
pub mod error;
pub mod request;
pub mod routes;

mod attachment_routes;
mod policy_list;
mod policy_routes;
mod tests;

use std::sync::{Arc, Mutex};

use axum::extract::State;
use betterlite_db::policy_persistence::attachment_row::AttachmentTableSource;
use betterlite_db::policy_persistence::{AttachmentFailure, PolicyFailure};
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::row_adapter::PolicyTableSource;
use betterlite_policy::validation::PolicyValidator;
use betterlite_policy::validation::lookup::{AliasDatabase, ModelRouter};
use chrono::{DateTime, Utc};

use self::error::PolicyCrudError;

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
