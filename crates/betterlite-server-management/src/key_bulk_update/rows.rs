use super::{error::BulkError, selection::Query};
use crate::key_patch_fields::Row;
use betterlite_db::{
    auxiliary_repository::repository::PrismaClient,
    budget_permission_rows::{JsonData, Timestamp},
    identity_rows::key::LiteLLMVerificationToken,
    key_repository::{decode::decode_mapping, table::RawTokenRow},
    postgres_store::errors::backend,
    table_ops::DEFAULT_QUERY_TIMEOUT,
};
use betterlite_server_base::audit_events::record::timestamp_text;
use chrono::NaiveDateTime;
use serde_json::Number;
use tokio::time::timeout;
use tokio_postgres::types::ToSql;

#[derive(Clone)]
pub struct StoredKey {
    pub row: LiteLLMVerificationToken,
    pub snapshot: Row,
}

const ACTIVE: &str = "SELECT row_to_json(v)::text FROM \"LiteLLM_VerificationToken\" v WHERE team_id = $1 AND (blocked = false OR blocked IS NULL) AND (expires IS NULL OR expires > $2) ORDER BY token ASC LIMIT 501";
const EXPLICIT: &str = "SELECT row_to_json(v)::text FROM \"LiteLLM_VerificationToken\" v WHERE team_id = $1 AND token = ANY($2)";
pub(super) const UNIQUE: &str = "SELECT row_to_json(x)::text FROM (SELECT v.*, to_jsonb(b.*) AS litellm_budget_table FROM \"LiteLLM_VerificationToken\" v LEFT JOIN \"LiteLLM_BudgetTable\" b ON v.budget_id = b.budget_id WHERE v.token = $1) x";
const KEY_VALUES: &str = "spend total_spend max_budget expires budget_reset_at created_at updated_at settings_updated_at last_active last_rotation_at key_rotation_at";
const BUDGET_VALUES: &str = "max_budget soft_budget temp_budget_increase budget_reset_at created_at updated_at temp_budget_expiry";
const ABSENT_RELATIONS: &str = "litellm_budget_table litellm_organization_table litellm_project_table object_permission jwt_key_mappings";

pub async fn select(
    client: Option<PrismaClient<'_>>,
    selection: Query<'_>,
) -> Result<Vec<StoredKey>, BulkError> {
    let rows = match selection {
        Query::Active { team_id, now } => {
            query(client, ACTIVE, &[&team_id, &now.naive_utc()]).await?
        }
        Query::Explicit { team_id, hashes } => {
            query(client, EXPLICIT, &[&team_id, &hashes]).await?
        }
    };
    rows.into_iter()
        .map(|snapshot| {
            let row = decode_mapping(snapshot.clone())?;
            Ok(StoredKey { row, snapshot })
        })
        .collect()
}

pub(super) async fn query(
    client: Option<PrismaClient<'_>>,
    sql: &str,
    parameters: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Row>, BulkError> {
    let database = client.ok_or(BulkError::Http {
        status: 500,
        message: "database is not connected",
    })?;
    let read = async {
        let connection = database.writer.session().await?;
        let records = connection.query(sql, parameters).await.map_err(backend)?;
        records
            .iter()
            .map(|record| {
                let JsonData::Object(fields) = RawTokenRow::from_row(record)?.0 else {
                    return Err(BulkError::Http {
                        status: 500,
                        message: "stored key is not an object",
                    });
                };
                Ok(prisma_record(fields))
            })
            .collect()
    };
    timeout(DEFAULT_QUERY_TIMEOUT, read).await?
}

#[must_use]
pub fn prisma_record(mut fields: Row) -> Row {
    for name in ABSENT_RELATIONS.split_whitespace() {
        fields.entry(name.to_owned()).or_insert(JsonData::Null);
    }
    prisma_values(&mut fields, KEY_VALUES);
    if let Some(JsonData::Object(budget)) = fields.get_mut("litellm_budget_table") {
        prisma_values(budget, BUDGET_VALUES);
    }
    fields
}

// Prisma hands a Float column to Python as a float and a DateTime column as an aware UTC datetime, so a response writes 0.0 and pydantic's timestamp text where jsonb writes 0 and a zone-less timestamp.
fn prisma_values(fields: &mut Row, names: &str) {
    for name in names.split_whitespace() {
        if let Some(JsonData::String(text)) = fields.get_mut(name)
            && let Ok(naive) = NaiveDateTime::parse_from_str(text.as_str(), "%Y-%m-%dT%H:%M:%S%.f")
        {
            *text = timestamp_text(Timestamp::Naive(naive).utc().fixed_offset(), "Z");
        }
        if let Some(JsonData::Number(number)) = fields.get_mut(name) {
            if let Some(value) = number.as_f64().and_then(Number::from_f64) {
                *number = value;
            }
        }
    }
}
