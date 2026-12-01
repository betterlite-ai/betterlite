pub mod compare;
pub mod create;
pub mod delete;
pub mod error;
#[cfg(any(test, feature = "fixtures"))]
pub mod fixtures;
pub mod list;
pub mod status;

mod tests;

use std::sync::{Arc, Mutex};

use betterlite_policy::records::db::PolicyDBResponse;
use betterlite_policy::records::version::{
    PolicyVersionCompareResponse, PolicyVersionListResponse,
};
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::row_adapter::{
    PolicyRow, PolicyTable, PolicyTableSource, PolicyVersionSourceRow, PolicyVersionTableSource,
};
use chrono::{DateTime, Utc};

use self::error::{PolicyVersionError, TableFailure};
use crate::policy_persistence::Deletion;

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

impl<Client> PolicyVersions<Client>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    pub async fn get_versions_by_policy_name(
        &self,
        policy_name: &str,
    ) -> Result<PolicyVersionListResponse, VersionError<Client>> {
        list::get_versions_by_policy_name(self, policy_name).await
    }

    pub async fn create_new_version(
        &self,
        policy_name: &str,
        source_policy_id: Option<&str>,
        created_by: Option<&str>,
    ) -> Result<PolicyDBResponse, VersionError<Client>> {
        create::create_new_version(self, policy_name, source_policy_id, created_by).await
    }

    pub async fn update_version_status(
        &self,
        policy_id: &str,
        new_status: &str,
        updated_by: Option<&str>,
    ) -> Result<PolicyDBResponse, VersionError<Client>> {
        status::update_version_status(self, policy_id, new_status, updated_by).await
    }

    pub async fn compare_versions(
        &self,
        policy_id_a: &str,
        policy_id_b: &str,
    ) -> Result<PolicyVersionCompareResponse, VersionError<Client>> {
        compare::compare_versions(self, policy_id_a, policy_id_b).await
    }

    pub async fn delete_all_versions(
        &self,
        policy_name: &str,
    ) -> Result<Deletion, VersionError<Client>> {
        delete::delete_all_versions(self, policy_name).await
    }
}
