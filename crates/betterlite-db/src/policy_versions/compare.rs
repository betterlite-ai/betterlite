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
    if version_a.inherit != version_b.inherit {
        diffs.insert(
            String::from("inherit"),
            diff(
                text_value(version_a.inherit.as_deref()),
                text_value(version_b.inherit.as_deref()),
            ),
        );
    }
    if version_a.description != version_b.description {
        diffs.insert(
            String::from("description"),
            diff(
                text_value(version_a.description.as_deref()),
                text_value(version_b.description.as_deref()),
            ),
        );
    }
    if version_a.guardrails_add != version_b.guardrails_add {
        diffs.insert(
            String::from("guardrails_add"),
            diff(
                JsonValue::Array(
                    version_a
                        .guardrails_add
                        .iter()
                        .cloned()
                        .map(JsonValue::String)
                        .collect(),
                ),
                JsonValue::Array(
                    version_b
                        .guardrails_add
                        .iter()
                        .cloned()
                        .map(JsonValue::String)
                        .collect(),
                ),
            ),
        );
    }
    if version_a.guardrails_remove != version_b.guardrails_remove {
        diffs.insert(
            String::from("guardrails_remove"),
            diff(
                JsonValue::Array(
                    version_a
                        .guardrails_remove
                        .iter()
                        .cloned()
                        .map(JsonValue::String)
                        .collect(),
                ),
                JsonValue::Array(
                    version_b
                        .guardrails_remove
                        .iter()
                        .cloned()
                        .map(JsonValue::String)
                        .collect(),
                ),
            ),
        );
    }
    if version_a.condition != version_b.condition {
        diffs.insert(
            String::from("condition"),
            diff(
                object_value(version_a.condition.as_ref()),
                object_value(version_b.condition.as_ref()),
            ),
        );
    }
    if version_a.pipeline != version_b.pipeline {
        diffs.insert(
            String::from("pipeline"),
            diff(
                object_value(version_a.pipeline.as_ref()),
                object_value(version_b.pipeline.as_ref()),
            ),
        );
    }
    diffs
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
