use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::key_repository::VerificationTokenRepository;
use betterlite_db::key_repository::table::columns::TokenColumn;
use betterlite_db::key_repository::table::{
    RawTokenRow, TOKEN_TABLE_ATTRIBUTE, TokenFilter, TokenValue,
};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use serde::Deserialize;

use crate::member_request_contracts::organization::OrganizationTableWithMembers;
use crate::organization_patch_v2::response::assemble;
use crate::organization_patch_v2::store::RawUpdate;

use super::error::LegacyError;
use super::state::OrganizationTables;

const FIND_ORGANIZATION_SQL: &str = r#"SELECT row_to_json(t)::text FROM "LiteLLM_OrganizationTable" AS t WHERE t."organization_id" = $1"#;
const UPDATE_ORGANIZATION_SQL: &str = r#"UPDATE "LiteLLM_OrganizationTable" AS t SET "organization_alias" = COALESCE(r."organization_alias", t."organization_alias"), "models" = COALESCE(r."models", t."models"), "spend" = COALESCE(r."spend", t."spend"), "metadata" = COALESCE(r."metadata", t."metadata"), "updated_by" = COALESCE(r."updated_by", t."updated_by"), "object_permission_id" = COALESCE(r."object_permission_id", t."object_permission_id"), "updated_at" = now() FROM jsonb_populate_record(NULL::"LiteLLM_OrganizationTable", $1::text::jsonb) AS r WHERE t."organization_id" = $2 RETURNING row_to_json(t)::text"#;
const MEMBERS_BY_ORGANIZATION_SQL: &str = r#"SELECT row_to_json(t)::text FROM "LiteLLM_OrganizationMembership" AS t WHERE t."organization_id" = $1"#;
const TEAMS_BY_ORGANIZATION_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_TeamTable" AS t WHERE t."organization_id" = $1"#;
const BUDGET_BY_ID_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_BudgetTable" AS t WHERE t."budget_id" = $1"#;
const DELETE_TEAMS_SQL: &str = r#"DELETE FROM "LiteLLM_TeamTable" WHERE "organization_id" = $1"#;
const DELETE_MEMBERSHIPS_SQL: &str =
    r#"DELETE FROM "LiteLLM_OrganizationMembership" WHERE "organization_id" = $1"#;
const DELETE_ORGANIZATION_SQL: &str = r#"DELETE FROM "LiteLLM_OrganizationTable" AS t WHERE t."organization_id" = $1 RETURNING row_to_json(t)::text"#;

#[derive(Debug, Deserialize)]
pub struct ExistingOrganization {
    #[serde(default)]
    pub budget_id: Option<String>,
    #[serde(default)]
    pub object_permission_id: Option<String>,
    #[serde(default)]
    pub metadata: Option<JsonData>,
}

#[derive(Debug, Deserialize)]
struct OrganizationRow {
    #[serde(default)]
    budget_id: Option<String>,
}

pub async fn find_existing(
    store: &PostgresStore,
    organization_id: &str,
) -> Result<Option<ExistingOrganization>, LegacyError> {
    let client = store.session().await?;
    let row = client
        .query_opt(FIND_ORGANIZATION_SQL, &[&organization_id])
        .await
        .map_err(backend)?;
    let Some(stored) = row else {
        return Ok(None);
    };
    let text: String = stored.try_get(0).map_err(backend)?;
    Ok(Some(serde_json::from_str(&text)?))
}

// Prisma's update(include=...): the six writable columns, then the row and its included relations
pub async fn update_organization(
    store: &PostgresStore,
    organization_id: &str,
    payload: &BTreeMap<String, JsonData>,
) -> Result<RawUpdate, LegacyError> {
    let document = serde_json::to_string(&JsonData::Object(payload.clone()))?;
    let client = store.session().await?;
    let Some(row) = client
        .query_opt(UPDATE_ORGANIZATION_SQL, &[&document, &organization_id])
        .await
        .map_err(backend)?
    else {
        return Err(LegacyError::UpdateNotFound {
            organization_id: organization_id.to_owned(),
        });
    };
    let text: String = row.try_get(0).map_err(backend)?;
    let organization: JsonData = serde_json::from_str(&text)?;
    let stored: OrganizationRow = serde_json::from_str(&text)?;
    raw_update(
        &client,
        organization,
        organization_id,
        stored.budget_id.as_deref(),
    )
    .await
}

async fn raw_update(
    client: &tokio_postgres::Client,
    organization: JsonData,
    organization_id: &str,
    budget_id: Option<&str>,
) -> Result<RawUpdate, LegacyError> {
    let members = load_rows(client, MEMBERS_BY_ORGANIZATION_SQL, organization_id).await?;
    let teams = load_rows(client, TEAMS_BY_ORGANIZATION_SQL, organization_id).await?;
    let budget = match budget_id {
        Some(budget_id) => load_budget(client, budget_id).await?,
        None => None,
    };
    Ok(RawUpdate {
        organization,
        members,
        teams,
        budget,
    })
}

async fn load_rows(
    client: &tokio_postgres::Client,
    sql: &str,
    organization_id: &str,
) -> Result<Vec<JsonData>, LegacyError> {
    let rows = client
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

async fn load_budget(
    client: &tokio_postgres::Client,
    budget_id: &str,
) -> Result<Option<JsonData>, LegacyError> {
    let Some(row) = client
        .query_opt(BUDGET_BY_ID_SQL, &[&budget_id])
        .await
        .map_err(backend)?
    else {
        return Ok(None);
    };
    let text: String = row.try_get(0).map_err(backend)?;
    Ok(Some(serde_json::from_str(&text)?))
}

async fn delete_rows(
    store: &PostgresStore,
    sql: &str,
    organization_id: &str,
) -> Result<(), LegacyError> {
    let client = store.session().await?;
    client
        .execute(sql, &[&organization_id])
        .await
        .map_err(backend)?;
    Ok(())
}

enum TokenAction {
    Hashes,
    Delete,
}

// one repository build for the two token-table operations, so the filter and table encoding live in one place
async fn apply_token_action(
    store: &PostgresStore,
    organization_id: &str,
    action: TokenAction,
) -> Result<Vec<String>, LegacyError> {
    let client = StoreTableClient {
        store,
        attributes: &[TOKEN_TABLE_ATTRIBUTE],
    };
    let repository = VerificationTokenRepository {
        database: Some(WriterPinnedClient::Writer(&client)),
    };
    let table = repository.table()?;
    let filter = organization_filter(organization_id);
    match action {
        TokenAction::Hashes => {
            let rows = table.find_many(&filter, None).await?;
            rows.iter().map(token_text).collect()
        }
        TokenAction::Delete => {
            table.delete(&filter).await?;
            Ok(Vec::new())
        }
    }
}

pub struct PostgresOrganizationTables;

#[async_trait]
impl OrganizationTables for PostgresOrganizationTables {
    async fn delete_teams(
        &self,
        store: &PostgresStore,
        organization_id: &str,
    ) -> Result<(), LegacyError> {
        delete_rows(store, DELETE_TEAMS_SQL, organization_id).await
    }

    async fn delete_memberships(
        &self,
        store: &PostgresStore,
        organization_id: &str,
    ) -> Result<(), LegacyError> {
        delete_rows(store, DELETE_MEMBERSHIPS_SQL, organization_id).await
    }

    async fn read_token_hashes(
        &self,
        store: &PostgresStore,
        organization_id: &str,
    ) -> Result<Vec<String>, LegacyError> {
        apply_token_action(store, organization_id, TokenAction::Hashes).await
    }

    async fn delete_tokens(
        &self,
        store: &PostgresStore,
        organization_id: &str,
    ) -> Result<(), LegacyError> {
        apply_token_action(store, organization_id, TokenAction::Delete)
            .await
            .map(|_| ())
    }

    async fn delete_organization(
        &self,
        store: &PostgresStore,
        organization_id: &str,
    ) -> Result<Option<OrganizationTableWithMembers>, LegacyError> {
        let client = store.session().await?;
        let Some(row) = client
            .query_opt(DELETE_ORGANIZATION_SQL, &[&organization_id])
            .await
            .map_err(backend)?
        else {
            return Ok(None);
        };
        let text: String = row.try_get(0).map_err(backend)?;
        let organization: JsonData = serde_json::from_str(&text)?;
        let stored: OrganizationRow = serde_json::from_str(&text)?;
        let raw = raw_update(
            &client,
            organization,
            organization_id,
            stored.budget_id.as_deref(),
        )
        .await?;
        assemble(raw)
            .map(Some)
            .map_err(|error| LegacyError::Internal(Box::new(error)))
    }
}

fn organization_filter(organization_id: &str) -> TokenFilter {
    TokenFilter(vec![(
        TokenColumn::OrganizationId,
        TokenValue::Text(organization_id.to_owned()),
    )])
}

fn token_text(row: &RawTokenRow) -> Result<String, LegacyError> {
    let JsonData::Object(fields) = &row.0 else {
        return Err(LegacyError::TokenRow);
    };
    let Some(JsonData::String(token)) = fields.get("token") else {
        return Err(LegacyError::TokenRow);
    };
    Ok(token.clone())
}
