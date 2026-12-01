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
    insert_text_diff(
        &mut diffs,
        "inherit",
        version_a.inherit.as_deref(),
        version_b.inherit.as_deref(),
    );
    insert_text_diff(
        &mut diffs,
        "description",
        version_a.description.as_deref(),
        version_b.description.as_deref(),
    );
    insert_list_diff(
        &mut diffs,
        "guardrails_add",
        &version_a.guardrails_add,
        &version_b.guardrails_add,
    );
    insert_list_diff(
        &mut diffs,
        "guardrails_remove",
        &version_a.guardrails_remove,
        &version_b.guardrails_remove,
    );
    insert_object_diff(
        &mut diffs,
        "condition",
        version_a.condition.as_ref(),
        version_b.condition.as_ref(),
    );
    insert_object_diff(
        &mut diffs,
        "pipeline",
        version_a.pipeline.as_ref(),
        version_b.pipeline.as_ref(),
    );
    diffs
}

fn insert_text_diff(
    diffs: &mut BTreeMap<String, JsonObject>,
    field: &str,
    value_a: Option<&str>,
    value_b: Option<&str>,
) {
    if value_a != value_b {
        diffs.insert(
            String::from(field),
            diff(text_value(value_a), text_value(value_b)),
        );
    }
}

fn insert_list_diff(
    diffs: &mut BTreeMap<String, JsonObject>,
    field: &str,
    value_a: &[String],
    value_b: &[String],
) {
    if value_a != value_b {
        diffs.insert(
            String::from(field),
            diff(list_value(value_a), list_value(value_b)),
        );
    }
}

fn insert_object_diff(
    diffs: &mut BTreeMap<String, JsonObject>,
    field: &str,
    value_a: Option<&JsonObject>,
    value_b: Option<&JsonObject>,
) {
    if value_a != value_b {
        diffs.insert(
            String::from(field),
            diff(object_value(value_a), object_value(value_b)),
        );
    }
}

fn list_value(values: &[String]) -> JsonValue {
    JsonValue::Array(values.iter().cloned().map(JsonValue::String).collect())
}

fn diff(version_a: JsonValue, version_b: JsonValue) -> JsonObject {
    let mut fields = JsonObject::new();
    fields.insert(String::from("version_a"), version_a);
    fields.insert(String::from("version_b"), version_b);
    fields
}

fn text_value(value: Option<&str>) -> JsonValue {
    match value {
        Some(text) => JsonValue::String(text.to_owned()),
        None => JsonValue::Null,
    }
}

fn object_value(value: Option<&JsonObject>) -> JsonValue {
    match value {
        Some(fields) => JsonValue::Object(fields.clone()),
        None => JsonValue::Null,
    }
}
