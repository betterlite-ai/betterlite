pub mod compare;
pub mod create;
pub mod delete;
pub mod error;
#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;
pub mod list;
pub mod status;

mod tests;

use std::sync::{Arc, Mutex};

use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::row_adapter::{
    PolicyRow, PolicyTable, PolicyTableSource, PolicyVersionSourceRow, PolicyVersionTableSource,
};
use chrono::{DateTime, Utc};

use self::error::{PolicyVersionError, TableFailure};

pub type PolicyFailure<Client> =
    <<Client as PolicyTableSource>::Table as PolicyTable<PolicyRow>>::Failure;

pub type SourceFailure<Client> =
    <<Client as PolicyVersionTableSource>::Table as PolicyTable<PolicyVersionSourceRow>>::Failure;

pub type VersionFailure<Client> = TableFailure<PolicyFailure<Client>, SourceFailure<Client>>;

pub type VersionError<Client> = PolicyVersionError<VersionFailure<Client>>;

// B3241's registry behind B3243's handle; LiteLLM's get_policy_registry() singleton becomes this field
#[derive(Clone)]
pub struct PolicyVersions<Client> {
    pub client: Client,
    pub registry: Arc<Mutex<PolicyRegistry>>,
    pub now: fn() -> DateTime<Utc>,
}
