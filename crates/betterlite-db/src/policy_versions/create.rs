use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;
use betterlite_policy::records::db::PolicyDBResponse;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicySort, PolicyTable as _, PolicyTableSource, PolicyVersionJson,
    PolicyVersionSourceRow, PolicyVersionTableSource, policy_db_response,
};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::error::{PolicyVersionError, TableFailure, VersionOperation};
use super::{PolicyVersions, VersionError};

#[derive(Serialize)]
struct DraftVersion<'request> {
    policy_name: &'request str,
    version_number: i32,
    version_status: &'static str,
    parent_version_id: &'request str,
    is_latest: bool,
    published_at: Option<DateTime<Utc>>,
    production_at: Option<DateTime<Utc>>,
    inherit: Option<&'request str>,
    description: Option<&'request str>,
    guardrails_add: &'request [String],
    guardrails_remove: &'request [String],
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    created_by: Option<&'request str>,
    updated_by: Option<&'request str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    condition: Option<&'request JsonObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pipeline: Option<&'request JsonObject>,
}

impl<Client> PolicyVersions<Client>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    pub async fn create_new_version(
        &self,
        policy_name: &str,
        source_policy_id: Option<&str>,
        created_by: Option<&str>,
    ) -> Result<PolicyDBResponse, VersionError<Client>> {
        let operation = VersionOperation::CreateVersion;
        let source = source_row(self, policy_name, source_policy_id, operation).await?;
        let next_number = prepare_draft(self, policy_name, operation).await?;
        let now = (self.now)();
        let (condition, pipeline) = version_objects(&source)
            .map_err(|failure| PolicyVersionError::Json(operation, failure).logged())?;
        let draft = DraftVersion {
            policy_name,
            version_number: next_number,
            version_status: "draft",
            parent_version_id: &source.policy_id,
            is_latest: true,
            published_at: None,
            production_at: None,
            inherit: source.inherit.as_deref(),
            description: source.description.as_deref(),
            guardrails_add: source.guardrails_add.as_deref().unwrap_or_default(),
            guardrails_remove: source.guardrails_remove.as_deref().unwrap_or_default(),
            created_at: now,
            updated_at: now,
            created_by,
            updated_by: created_by,
            condition: condition.as_ref(),
            pipeline: pipeline.as_ref(),
        };
        let data = operation.clause(&draft)?;
        let created = self
            .client
            .policy_table()
            .create(data)
            .await
            .map_err(|failure| {
                PolicyVersionError::Database(operation, TableFailure::Policy(failure)).logged()
            })?;
        Ok(policy_db_response(&created))
    }
}

async fn source_row<Client>(
    versions: &PolicyVersions<Client>,
    policy_name: &str,
    source_policy_id: Option<&str>,
    operation: VersionOperation,
) -> Result<PolicyVersionSourceRow, VersionError<Client>>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    let filter = source_filter(policy_name, source_policy_id);
    let rows = versions
        .client
        .policy_version_source_table()
        .find_many(Some(filter), None)
        .await
        .map_err(|failure| {
            PolicyVersionError::Database(operation, TableFailure::Source(failure)).logged()
        })?;
    let found = rows.into_iter().next();
    match source_policy_id {
        Some(policy_id) => {
            let Some(row) = found else {
                return Err(
                    PolicyVersionError::SourceNotFound(operation, policy_id.to_owned()).logged(),
                );
            };
            if row.policy_name == policy_name {
                return Ok(row);
            }
            Err(PolicyVersionError::SourceNameMismatch(
                operation,
                row.policy_name,
                policy_name.to_owned(),
            )
            .logged())
        }
        None => found.ok_or_else(|| {
            PolicyVersionError::NoProduction(operation, policy_name.to_owned()).logged()
        }),
    }
}

fn source_filter(policy_name: &str, source_policy_id: Option<&str>) -> PolicyClause {
    match source_policy_id {
        Some(policy_id) => PolicyClause::from([(
            String::from("policy_id"),
            JsonValue::String(policy_id.to_owned()),
        )]),
        None => PolicyClause::from([
            (
                String::from("policy_name"),
                JsonValue::String(policy_name.to_owned()),
            ),
            (
                String::from("version_status"),
                JsonValue::String(String::from("production")),
            ),
        ]),
    }
}

async fn prepare_draft<Client>(
    versions: &PolicyVersions<Client>,
    policy_name: &str,
    operation: VersionOperation,
) -> Result<i32, VersionError<Client>>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    let filter = PolicyClause::from([(
        String::from("policy_name"),
        JsonValue::String(policy_name.to_owned()),
    )]);
    let order = PolicyOrder::from([(String::from("version_number"), PolicySort::Desc)]);
    let latest = versions
        .client
        .policy_version_source_table()
        .find_many(Some(filter.clone()), Some(order))
        .await
        .map_err(|failure| {
            PolicyVersionError::Database(operation, TableFailure::Source(failure)).logged()
        })?;
    let next = latest
        .first()
        .map_or(1, |row| row.version_number.saturating_add(1));
    let clear = PolicyClause::from([(String::from("is_latest"), JsonValue::Bool(false))]);
    versions
        .client
        .policy_table()
        .update_many(filter, clear)
        .await
        .map_err(|failure| {
            PolicyVersionError::Database(operation, TableFailure::Policy(failure)).logged()
        })?;
    Ok(next)
}

fn version_objects(
    source: &PolicyVersionSourceRow,
) -> Result<(Option<JsonObject>, Option<JsonObject>), serde_json::Error> {
    let condition = version_object(source.condition.as_ref())?;
    let pipeline = version_object(source.pipeline.as_ref())?;
    Ok((condition, pipeline))
}

fn version_object(
    value: Option<&PolicyVersionJson>,
) -> Result<Option<JsonObject>, serde_json::Error> {
    match value {
        Some(PolicyVersionJson::Object(object)) => Ok(Some(object.clone())),
        Some(PolicyVersionJson::Text(text)) => serde_json::from_str(text).map(Some),
        None => Ok(None),
    }
}
