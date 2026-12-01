use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::version::PolicyVersionListResponse;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicySort, PolicyTable as _, PolicyTableSource,
    PolicyVersionTableSource, policy_db_response,
};

use super::error::{PolicyVersionError, TableFailure, VersionOperation};
use super::{PolicyVersions, VersionError};

pub(super) async fn get_versions_by_policy_name<Client>(
    versions: &PolicyVersions<Client>,
    policy_name: &str,
) -> Result<PolicyVersionListResponse, VersionError<Client>>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    let operation = VersionOperation::GetVersions;
    let filter = PolicyClause::from([(
        String::from("policy_name"),
        JsonValue::String(policy_name.to_owned()),
    )]);
    let order = PolicyOrder::from([(String::from("version_number"), PolicySort::Desc)]);
    let rows = versions
        .client
        .policy_table()
        .find_many(Some(filter), Some(order))
        .await
        .map_err(|failure| {
            PolicyVersionError::Database(operation, TableFailure::Policy(failure)).logged()
        })?;
    let listed: Vec<_> = rows.iter().map(policy_db_response).collect();
    let total_count = i64::try_from(listed.len()).unwrap_or(i64::MAX);
    Ok(PolicyVersionListResponse {
        policy_name: policy_name.to_owned(),
        versions: listed,
        total_count,
    })
}
