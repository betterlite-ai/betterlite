use std::sync::PoisonError;

use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;
use betterlite_policy::records::db::PolicyDBResponse;
use betterlite_policy::registry::{
    PolicySource, RawGuardrailLists, RawGuardrails, RawPolicy, parse_policy,
};
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyTable as _, PolicyTableSource, PolicyVersionTableSource, policy_db_response,
};
use betterlite_policy::values::{ModelPatterns, PolicyCondition};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::error::{PolicyVersionError, TableFailure, VersionOperation};
use super::{PolicyVersions, VersionError};

const DRAFT: &str = "draft";
const PUBLISHED: &str = "published";
const PRODUCTION: &str = "production";

struct StatusChange<'request> {
    policy_id: &'request str,
    policy_name: &'request str,
    current: &'request str,
    updated_by: Option<&'request str>,
    operation: VersionOperation,
}

#[derive(Serialize)]
struct PublishedUpdate<'request> {
    version_status: &'static str,
    published_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    updated_by: Option<&'request str>,
}

#[derive(Serialize)]
struct DemotedProduction<'request> {
    version_status: &'static str,
    updated_at: DateTime<Utc>,
    updated_by: Option<&'request str>,
}

#[derive(Serialize)]
struct PromotedVersion<'request> {
    version_status: &'static str,
    production_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    updated_by: Option<&'request str>,
}

impl<'request> StatusChange<'request> {
    fn published_update(&self, now: DateTime<Utc>) -> PublishedUpdate<'request> {
        PublishedUpdate {
            version_status: PUBLISHED,
            published_at: now,
            updated_at: now,
            updated_by: self.updated_by,
        }
    }
}

impl<Client> PolicyVersions<Client>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    pub async fn update_version_status(
        &self,
        policy_id: &str,
        new_status: &str,
        updated_by: Option<&str>,
    ) -> Result<PolicyDBResponse, VersionError<Client>> {
        let operation = VersionOperation::UpdateStatus;
        if !matches!(new_status, PUBLISHED | PRODUCTION) {
            return Err(
                PolicyVersionError::InvalidStatus(operation, new_status.to_owned()).logged(),
            );
        }
        let filter = PolicyClause::from([(
            String::from("policy_id"),
            JsonValue::String(policy_id.to_owned()),
        )]);
        let found = self
            .client
            .policy_table()
            .find_unique(filter)
            .await
            .map_err(|failure| {
                PolicyVersionError::Database(operation, TableFailure::Policy(failure)).logged()
            })?;
        let row = found.ok_or_else(|| {
            PolicyVersionError::PolicyNotFound(operation, policy_id.to_owned()).logged()
        })?;
        let current = row
            .version_status
            .clone()
            .unwrap_or_else(|| String::from(PRODUCTION));
        let change = StatusChange {
            policy_id,
            policy_name: &row.policy_name,
            current: &current,
            updated_by,
            operation,
        };
        if new_status == PUBLISHED {
            return publish(self, &change).await;
        }
        promote(self, &change).await
    }
}

async fn publish<Client>(
    versions: &PolicyVersions<Client>,
    change: &StatusChange<'_>,
) -> Result<PolicyDBResponse, VersionError<Client>>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    if change.current != DRAFT {
        return Err(PolicyVersionError::OnlyDraftCanBePublished(
            change.operation,
            change.current.to_owned(),
        )
        .logged());
    }
    let changes = change.published_update((versions.now)());
    update_row(versions, change.policy_id, &changes, change.operation).await
}

async fn promote<Client>(
    versions: &PolicyVersions<Client>,
    change: &StatusChange<'_>,
) -> Result<PolicyDBResponse, VersionError<Client>>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    if change.current != DRAFT && change.current != PUBLISHED {
        return Err(PolicyVersionError::OnlyDraftOrPublished(
            change.operation,
            change.current.to_owned(),
        )
        .logged());
    }
    if change.current == DRAFT {
        return Err(PolicyVersionError::DraftCannotBePromoted(change.operation).logged());
    }
    let now = (versions.now)();
    demote_production(versions, change, now).await?;
    let changes = PromotedVersion {
        version_status: PRODUCTION,
        production_at: now,
        updated_at: now,
        updated_by: change.updated_by,
    };
    let response = update_row(versions, change.policy_id, &changes, change.operation).await?;
    swap_registry(versions, change.policy_name, &response, change.operation)?;
    Ok(response)
}

async fn demote_production<Client>(
    versions: &PolicyVersions<Client>,
    change: &StatusChange<'_>,
    now: DateTime<Utc>,
) -> Result<(), VersionError<Client>>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    let filter = PolicyClause::from([
        (
            String::from("policy_name"),
            JsonValue::String(change.policy_name.to_owned()),
        ),
        (
            String::from("version_status"),
            JsonValue::String(String::from(PRODUCTION)),
        ),
    ]);
    let changes = DemotedProduction {
        version_status: PUBLISHED,
        updated_at: now,
        updated_by: change.updated_by,
    };
    let data = change.operation.clause(&changes)?;
    versions
        .client
        .policy_table()
        .update_many(filter, data)
        .await
        .map_err(|failure| {
            PolicyVersionError::Database(change.operation, TableFailure::Policy(failure)).logged()
        })?;
    Ok(())
}

async fn update_row<Client, Changes>(
    versions: &PolicyVersions<Client>,
    policy_id: &str,
    changes: &Changes,
    operation: VersionOperation,
) -> Result<PolicyDBResponse, VersionError<Client>>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
    Changes: Serialize,
{
    let data = operation.clause(changes)?;
    let updated = versions
        .client
        .policy_table()
        .update(
            PolicyClause::from([(
                String::from("policy_id"),
                JsonValue::String(policy_id.to_owned()),
            )]),
            data,
        )
        .await
        .map_err(|failure| {
            PolicyVersionError::Database(operation, TableFailure::Policy(failure)).logged()
        })?;
    Ok(policy_db_response(&updated))
}

fn swap_registry<Client>(
    versions: &PolicyVersions<Client>,
    policy_name: &str,
    response: &PolicyDBResponse,
    operation: VersionOperation,
) -> Result<(), VersionError<Client>>
where
    Client: PolicyTableSource + PolicyVersionTableSource,
{
    let mut registry = versions
        .registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    registry.remove_policy(policy_name);
    let raw = raw_policy(response)
        .map_err(|failure| PolicyVersionError::Json(operation, failure).logged())?;
    let policy = parse_policy(policy_name, raw)
        .map_err(|failure| PolicyVersionError::RegistryParse(operation, failure).logged())?;
    registry.add_policy(policy_name, policy, PolicySource::Db);
    Ok(())
}

fn raw_policy(response: &PolicyDBResponse) -> Result<RawPolicy, serde_json::Error> {
    let condition = match &response.condition {
        Some(fields) => condition_from(fields)?,
        None => None,
    };
    let pipeline = match &response.pipeline {
        Some(fields) => Some(stored_value(fields)?),
        None => None,
    };
    Ok(RawPolicy {
        inherit: response.inherit.clone(),
        description: response.description.clone(),
        guardrails: Some(RawGuardrails::Lists(RawGuardrailLists {
            add: Some(response.guardrails_add.clone()),
            remove: Some(response.guardrails_remove.clone()),
        })),
        condition,
        pipeline,
    })
}

fn condition_from(fields: &JsonObject) -> Result<Option<PolicyCondition>, serde_json::Error> {
    if fields.is_empty() {
        return Ok(None);
    }
    // LiteLLM passes condition_data.get("model") straight through, and PolicyCondition takes None
    let model = match fields.get("model") {
        Some(JsonValue::Null) | None => None,
        Some(value) => Some(stored_value::<ModelPatterns, _>(value)?),
    };
    Ok(Some(PolicyCondition { model }))
}

// The stored JSON columns decode through the same tree serde writes, since the pipeline and condition types are serde
fn stored_value<T, Value>(value: &Value) -> Result<T, serde_json::Error>
where
    T: DeserializeOwned,
    Value: Serialize + ?Sized,
{
    match serde_json::to_string(value) {
        Ok(text) => serde_json::from_str(&text),
        Err(error) => Err(error),
    }
}
