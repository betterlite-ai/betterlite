use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use serde::Deserialize;

use super::error::PatchError;
use super::state::PatchWrites;

const ORGANIZATION_BY_ID_SQL: &str = r#"SELECT row_to_json(t)::text FROM "LiteLLM_OrganizationTable" AS t WHERE t."organization_id" = $1"#;
const MEMBERS_BY_ORGANIZATION_SQL: &str = r#"SELECT row_to_json(t)::text FROM "LiteLLM_OrganizationMembership" AS t WHERE t."organization_id" = $1"#;
const TEAMS_BY_ORGANIZATION_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_TeamTable" AS t WHERE t."organization_id" = $1"#;
const BUDGET_BY_ID_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_BudgetTable" AS t WHERE t."budget_id" = $1"#;
const ORGANIZATION_TABLE: &str = "LiteLLM_OrganizationTable";
const BUDGET_TABLE: &str = "LiteLLM_BudgetTable";
const PERMISSION_TABLE: &str = "LiteLLM_ObjectPermissionTable";

#[derive(Debug, Deserialize)]
pub struct ExistingOrganization {
    pub budget_id: String,
    #[serde(default)]
    pub object_permission_id: Option<String>,
}

pub struct PatchWrite {
    pub organization_id: String,
    pub permission_record: Option<BTreeMap<String, JsonData>>,
    pub budget_id: String,
    pub budget_write: Option<BTreeMap<String, JsonData>>,
    pub organization_write: BTreeMap<String, JsonData>,
}

pub struct RawUpdate {
    pub organization: JsonData,
    pub members: Vec<JsonData>,
    pub teams: Vec<JsonData>,
    pub budget: Option<JsonData>,
}

pub async fn find_organization(
    store: &PostgresStore,
    organization_id: &str,
) -> Result<Option<ExistingOrganization>, PatchError> {
    let client = store.session().await?;
    let row = client
        .query_opt(ORGANIZATION_BY_ID_SQL, &[&organization_id])
        .await
        .map_err(backend)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let text: String = row.try_get(0).map_err(backend)?;
    Ok(Some(serde_json::from_str(&text)?))
}

pub struct PostgresPatchWrites;

#[async_trait]
impl PatchWrites for PostgresPatchWrites {
    async fn apply(
        &self,
        store: &PostgresStore,
        write: &PatchWrite,
    ) -> Result<RawUpdate, PatchError> {
        apply_postgres(store, write).await
    }
}

async fn apply_postgres(
    store: &PostgresStore,
    write: &PatchWrite,
) -> Result<RawUpdate, PatchError> {
    let mut client = store.session().await?;
    let transaction = client.transaction().await.map_err(backend)?;
    if let Some(record) = &write.permission_record {
        upsert_permission(&transaction, record).await?;
    }
    if let Some(budget_write) = &write.budget_write {
        update_budget(&transaction, &write.budget_id, budget_write).await?;
    }
    let organization = update_organization(&transaction, write).await?;
    let members = load_rows(
        &transaction,
        MEMBERS_BY_ORGANIZATION_SQL,
        &write.organization_id,
    )
    .await?;
    let teams = load_rows(
        &transaction,
        TEAMS_BY_ORGANIZATION_SQL,
        &write.organization_id,
    )
    .await?;
    let budget = load_optional_row(&transaction, BUDGET_BY_ID_SQL, &write.budget_id).await?;
    transaction.commit().await.map_err(backend)?;
    Ok(RawUpdate {
        organization,
        members,
        teams,
        budget,
    })
}

async fn upsert_permission(
    transaction: &DbSession<'_>,
    record: &BTreeMap<String, JsonData>,
) -> Result<(), PatchError> {
    let sql = upsert_sql(PERMISSION_TABLE, "\"object_permission_id\"", record);
    let payload = serde_json::to_string(&JsonData::Object(record.clone()))?;
    transaction
        .execute(&sql, &[&payload])
        .await
        .map_err(backend)?;
    Ok(())
}

async fn update_budget(
    transaction: &DbSession<'_>,
    budget_id: &str,
    document: &BTreeMap<String, JsonData>,
) -> Result<(), PatchError> {
    let sql = update_sql(BUDGET_TABLE, "\"budget_id\"", document);
    let payload = serde_json::to_string(&JsonData::Object(document.clone()))?;
    let row = transaction
        .query_opt(&sql, &[&payload, &budget_id])
        .await
        .map_err(backend)?;
    if row.is_none() {
        return Err(PatchError::BudgetMissing {
            budget_id: budget_id.to_owned(),
        });
    }
    Ok(())
}

async fn update_organization(
    transaction: &DbSession<'_>,
    write: &PatchWrite,
) -> Result<JsonData, PatchError> {
    let sql = update_sql(
        ORGANIZATION_TABLE,
        "\"organization_id\"",
        &write.organization_write,
    );
    let payload = serde_json::to_string(&JsonData::Object(write.organization_write.clone()))?;
    let row = transaction
        .query_opt(&sql, &[&payload, &write.organization_id])
        .await
        .map_err(backend)?
        .ok_or(PatchError::OrganizationVanished)?;
    let text: String = row.try_get(0).map_err(backend)?;
    Ok(serde_json::from_str(&text)?)
}

async fn load_rows(
    transaction: &DbSession<'_>,
    sql: &str,
    organization_id: &str,
) -> Result<Vec<JsonData>, PatchError> {
    let rows = transaction
        .query(sql, &[&organization_id])
        .await
        .map_err(backend)?;
    let mut values = Vec::with_capacity(rows.len());
    for row in &rows {
        let text: String = row.try_get(0).map_err(backend)?;
        values.push(serde_json::from_str(&text)?);
    }
    Ok(values)
}

async fn load_optional_row(
    transaction: &DbSession<'_>,
    sql: &str,
    id: &str,
) -> Result<Option<JsonData>, PatchError> {
    let Some(row) = transaction.query_opt(sql, &[&id]).await.map_err(backend)? else {
        return Ok(None);
    };
    let text: String = row.try_get(0).map_err(backend)?;
    Ok(Some(serde_json::from_str(&text)?))
}

fn upsert_sql(table: &str, key: &str, document: &BTreeMap<String, JsonData>) -> String {
    let columns: Vec<String> = document.keys().map(|name| quoted(name)).collect();
    let values: Vec<String> = columns.iter().map(|column| format!("r.{column}")).collect();
    let conflict: Vec<String> = columns
        .iter()
        .map(|column| format!("{column} = EXCLUDED.{column}"))
        .collect();
    format!(
        "INSERT INTO \"{table}\" AS t ({}) SELECT {} FROM jsonb_populate_record(NULL::\"{table}\", $1::text::jsonb) AS r ON CONFLICT ({key}) DO UPDATE SET {} RETURNING row_to_json(t)::text",
        columns.join(", "),
        values.join(", "),
        conflict.join(", "),
    )
}

fn update_sql(table: &str, key: &str, document: &BTreeMap<String, JsonData>) -> String {
    let mut assignments: Vec<String> = document
        .keys()
        .map(|name| {
            let column = quoted(name);
            format!("{column} = r.{column}")
        })
        .collect();
    if !document.contains_key("updated_at") {
        assignments.push(String::from("\"updated_at\" = now()"));
    }
    format!(
        "UPDATE \"{table}\" AS t SET {} FROM jsonb_populate_record(NULL::\"{table}\", $1::text::jsonb) AS r WHERE t.{key} = $2 RETURNING row_to_json(t)::text",
        assignments.join(", "),
    )
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
