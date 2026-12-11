use super::{error::BulkError, selection::Query};
use crate::key_patch_fields::Row;
use betterlite_db::{
    auxiliary_repository::repository::PrismaClient,
    budget_permission_rows::JsonData,
    identity_rows::key::LiteLLMVerificationToken,
    key_repository::{decode::decode_mapping, table::RawTokenRow},
    postgres_store::errors::backend,
    table_ops::DEFAULT_QUERY_TIMEOUT,
};
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout;
use tokio_postgres::types::ToSql;

#[derive(Clone)]
pub struct StoredKey {
    pub row: LiteLLMVerificationToken,
    pub snapshot: Row,
}

const ACTIVE: &str = "SELECT row_to_json(v)::text FROM \"LiteLLM_VerificationToken\" v WHERE team_id = $1 AND (blocked = false OR blocked IS NULL) AND (expires IS NULL OR expires > $2) ORDER BY token ASC LIMIT 501";
const EXPLICIT: &str = "SELECT row_to_json(v)::text FROM \"LiteLLM_VerificationToken\" v WHERE team_id = $1 AND token = ANY($2)";
const UNIQUE: &str = "SELECT row_to_json(x)::text FROM (SELECT v.*, to_jsonb(b.*) AS litellm_budget_table FROM \"LiteLLM_VerificationToken\" v LEFT JOIN \"LiteLLM_BudgetTable\" b ON v.budget_id = b.budget_id WHERE v.token = $1) x";

pub async fn refetch(
    client: Option<PrismaClient<'_>>,
    key: &SecretString,
) -> Result<Option<Row>, BulkError> {
    let hashed = hash_token_if_needed(key.expose_secret());
    let rows = query(client, UNIQUE, &[&hashed]).await?;
    Ok(rows.into_iter().next())
}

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
            Ok(StoredKey {
                row: decode_mapping(snapshot.clone())?,
                snapshot,
            })
        })
        .collect()
}

async fn query(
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
    timeout(DEFAULT_QUERY_TIMEOUT, read)
        .await
        .map_err(|_| BulkError::Http {
            status: 500,
            message: "key query timed out",
        })?
}

pub fn prisma_record(mut fields: Row) -> Row {
    for name in [
        "litellm_budget_table",
        "litellm_organization_table",
        "litellm_project_table",
        "object_permission",
        "jwt_key_mappings",
    ] {
        fields.entry(name.to_owned()).or_insert(JsonData::Null);
    }
    fields
}
