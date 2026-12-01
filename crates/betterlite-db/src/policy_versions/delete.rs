use std::sync::PoisonError;

use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::registry::PolicySource;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyTable as _, PolicyTableSource, PolicyVersionTableSource,
};

use super::error::{PolicyVersionError, TableFailure, VersionOperation};
use super::{PolicyVersions, VersionError};
use crate::policy_persistence::Deletion;

const CONFIG_RESTORED: &str =
    "All DB versions were deleted. The config-defined policy with the same name is active again.";

impl<Client> PolicyVersions<Client>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    pub async fn delete_all_versions(
        &self,
        policy_name: &str,
    ) -> Result<Deletion, VersionError<Client>> {
        let operation = VersionOperation::DeleteVersions;
        let filter = PolicyClause::from([(
            String::from("policy_name"),
            JsonValue::String(policy_name.to_owned()),
        )]);
        self.client
            .policy_table()
            .delete_many(filter)
            .await
            .map_err(|failure| {
                PolicyVersionError::Database(operation, TableFailure::Policy(failure)).logged()
            })?;
        let config_restored = {
            let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
            registry.remove_policy(policy_name);
            registry.sources.get(policy_name) == Some(&PolicySource::Config)
        };
        let message = format!("All versions of policy '{policy_name}' deleted successfully");
        if config_restored {
            return Ok(Deletion {
                message,
                warning: Some(CONFIG_RESTORED.to_owned()),
            });
        }
        Ok(Deletion {
            message,
            warning: None,
        })
    }
}
