use std::collections::BTreeMap;

use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;
use betterlite_policy::records::db::PolicyDBResponse;
use betterlite_policy::records::version::PolicyVersionCompareResponse;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyTable as _, PolicyTableSource, PolicyVersionTableSource, policy_db_response,
};

use super::error::{PolicyVersionError, TableFailure, VersionOperation};
use super::{PolicyVersions, VersionError};

impl<Client> PolicyVersions<Client>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    pub async fn compare_versions(
        &self,
        policy_id_a: &str,
        policy_id_b: &str,
    ) -> Result<PolicyVersionCompareResponse, VersionError<Client>> {
        let operation = VersionOperation::CompareVersions;
        let table = self.client.policy_table();
        let filter_a = PolicyClause::from([(
            String::from("policy_id"),
            JsonValue::String(policy_id_a.to_owned()),
        )]);
        let filter_b = PolicyClause::from([(
            String::from("policy_id"),
            JsonValue::String(policy_id_b.to_owned()),
        )]);
        let found_a = table.find_unique(filter_a).await.map_err(|failure| {
            PolicyVersionError::Database(operation, TableFailure::Policy(failure)).logged()
        })?;
        let found_b = table.find_unique(filter_b).await.map_err(|failure| {
            PolicyVersionError::Database(operation, TableFailure::Policy(failure)).logged()
        })?;
        let Some(row_a) = found_a else {
            return Err(
                PolicyVersionError::PolicyNotFound(operation, policy_id_a.to_owned()).logged(),
            );
        };
        let Some(row_b) = found_b else {
            return Err(
                PolicyVersionError::PolicyNotFound(operation, policy_id_b.to_owned()).logged(),
            );
        };
        let version_a = policy_db_response(&row_a);
        let version_b = policy_db_response(&row_b);
        let diffs = field_diffs(&version_a, &version_b);
        Ok(PolicyVersionCompareResponse {
            version_a,
            version_b,
            field_diffs: diffs,
        })
    }
}

fn field_diffs(
    version_a: &PolicyDBResponse,
    version_b: &PolicyDBResponse,
) -> BTreeMap<String, JsonObject> {
    let mut diffs = BTreeMap::new();
    insert_diff(
        &mut diffs,
        "inherit",
        version_a.inherit.as_deref(),
        version_b.inherit.as_deref(),
    );
    insert_diff(
        &mut diffs,
        "description",
        version_a.description.as_deref(),
        version_b.description.as_deref(),
    );
    insert_diff(
        &mut diffs,
        "guardrails_add",
        version_a.guardrails_add.as_slice(),
        version_b.guardrails_add.as_slice(),
    );
    insert_diff(
        &mut diffs,
        "guardrails_remove",
        version_a.guardrails_remove.as_slice(),
        version_b.guardrails_remove.as_slice(),
    );
    insert_diff(
        &mut diffs,
        "condition",
        version_a.condition.as_ref(),
        version_b.condition.as_ref(),
    );
    insert_diff(
        &mut diffs,
        "pipeline",
        version_a.pipeline.as_ref(),
        version_b.pipeline.as_ref(),
    );
    diffs
}

fn insert_diff<Value>(
    diffs: &mut BTreeMap<String, JsonObject>,
    field: &str,
    value_a: Value,
    value_b: Value,
) where
    Value: DiffValue + PartialEq,
{
    if value_a != value_b {
        diffs.insert(
            String::from(field),
            diff(value_a.to_json(), value_b.to_json()),
        );
    }
}

trait DiffValue {
    fn to_json(&self) -> JsonValue;
}

impl DiffValue for Option<&str> {
    fn to_json(&self) -> JsonValue {
        match self {
            Some(text) => JsonValue::String(String::from(*text)),
            None => JsonValue::Null,
        }
    }
}

impl DiffValue for &[String] {
    fn to_json(&self) -> JsonValue {
        JsonValue::Array(self.iter().cloned().map(JsonValue::String).collect())
    }
}

impl DiffValue for Option<&JsonObject> {
    fn to_json(&self) -> JsonValue {
        match self {
            Some(fields) => JsonValue::Object((*fields).clone()),
            None => JsonValue::Null,
        }
    }
}

fn diff(version_a: JsonValue, version_b: JsonValue) -> JsonObject {
    let mut fields = JsonObject::new();
    fields.insert(String::from("version_a"), version_a);
    fields.insert(String::from("version_b"), version_b);
    fields
}
