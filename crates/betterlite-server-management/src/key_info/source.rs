use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::atomic::Ordering;

use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;

// ast-grep-ignore: no-long-names - the shared B816 attach keeps its name
use crate::object_permissions::attach::attach_object_permission_to_dict;
use crate::object_permissions::error::ObjectPermissionError;

pub type KeyInfoRow = BTreeMap<String, JsonData>;

// `get_data`'s key token read joins the budget relation the include asks for
const LIVE_KEY_SQL: &str = concat!(
    "SELECT to_jsonb(t.*)::text, to_jsonb(b.*)::text FROM \"LiteLLM_VerificationToken\" t ",
    "LEFT JOIN \"LiteLLM_BudgetTable\" b ON t.budget_id = b.budget_id WHERE t.token = $1"
);
const ALIAS_KEYS_SQL: &str = concat!(
    "SELECT to_jsonb(t.*)::text, to_jsonb(b.*)::text FROM \"LiteLLM_VerificationToken\" t ",
    "LEFT JOIN \"LiteLLM_BudgetTable\" b ON t.budget_id = b.budget_id ",
    "WHERE t.key_alias = ANY($1)"
);
// get_data's find_all orders by spend descending, the query order the v2 response inherits
const TOKEN_KEYS_SQL: &str = concat!(
    "SELECT to_jsonb(t.*)::text, to_jsonb(b.*)::text FROM \"LiteLLM_VerificationToken\" t ",
    "LEFT JOIN \"LiteLLM_BudgetTable\" b ON t.budget_id = b.budget_id ",
    "WHERE t.token = ANY($1) ORDER BY t.spend DESC"
);
// _find_deleted_key_info: find_first ordered by deleted_at descending
const DELETED_KEY_SQL: &str = concat!(
    "SELECT to_jsonb(t.*)::text FROM \"LiteLLM_DeletedVerificationToken\" t ",
    "WHERE t.token = $1 ORDER BY t.deleted_at DESC LIMIT 1"
);

#[derive(Debug, thiserror::Error)]
pub enum KeyInfoSourceError {
    #[error("the database read failed")]
    Database(#[from] DbError),
    #[error("the stored key row is not readable JSON")]
    Row(#[source] serde_json::Error),
    #[error("the live verification token could not be decoded")]
    Token(#[source] TokenDecodeError),
    #[error("the stored key row is not a JSON object")]
    RowObject,
    #[error("the object permission could not be attached")]
    Permission(#[source] ObjectPermissionError),
}

// the seam the two key-info routes read through; production goes to Postgres and tests script the answers
pub trait KeyInfoSource {
    fn find_live(
        &self,
        hashed_key: &str,
    ) -> impl Future<Output = Result<Option<KeyInfoRow>, KeyInfoSourceError>> + Send;

    fn find_deleted(
        &self,
        hashed_key: Option<&str>,
    ) -> impl Future<Output = Result<Option<KeyInfoRow>, KeyInfoSourceError>> + Send;

    fn find_by_aliases(
        &self,
        aliases: &[String],
    ) -> impl Future<Output = Result<Vec<KeyInfoRow>, KeyInfoSourceError>> + Send;

    fn find_by_tokens(
        &self,
        tokens: &[String],
    ) -> impl Future<Output = Result<Vec<KeyInfoRow>, KeyInfoSourceError>> + Send;

    fn attach_object_permission(
        &self,
        row: &mut KeyInfoRow,
    ) -> impl Future<Output = Result<(), KeyInfoSourceError>> + Send;
}

impl KeyInfoSource for PrismaClient<'_> {
    fn find_live(
        &self,
        hashed_key: &str,
    ) -> impl Future<Output = Result<Option<KeyInfoRow>, KeyInfoSourceError>> + Send {
        find_one(*self, LIVE_KEY_SQL, Some(hashed_key))
    }

    fn find_deleted(
        &self,
        hashed_key: Option<&str>,
    ) -> impl Future<Output = Result<Option<KeyInfoRow>, KeyInfoSourceError>> + Send {
        find_one(*self, DELETED_KEY_SQL, hashed_key)
    }

    fn find_by_aliases(
        &self,
        aliases: &[String],
    ) -> impl Future<Output = Result<Vec<KeyInfoRow>, KeyInfoSourceError>> + Send {
        find_with_keys(*self, ALIAS_KEYS_SQL, aliases)
    }

    fn find_by_tokens(
        &self,
        tokens: &[String],
    ) -> impl Future<Output = Result<Vec<KeyInfoRow>, KeyInfoSourceError>> + Send {
        find_with_keys(*self, TOKEN_KEYS_SQL, tokens)
    }

    fn attach_object_permission(
        &self,
        row: &mut KeyInfoRow,
    ) -> impl Future<Output = Result<(), KeyInfoSourceError>> + Send {
        attach_permission(*self, row)
    }
}

async fn attach_permission(
    client: PrismaClient<'_>,
    row: &mut KeyInfoRow,
) -> Result<(), KeyInfoSourceError> {
    // ast-grep-ignore: no-long-names - the shared B816 attach keeps its name
    attach_object_permission_to_dict(row, Some(client))
        .await
        .map_err(KeyInfoSourceError::Permission)
}

async fn find_one(
    client: PrismaClient<'_>,
    sql: &str,
    key: Option<&str>,
) -> Result<Option<KeyInfoRow>, KeyInfoSourceError> {
    let params: &[&(dyn ToSql + Sync)] = &[&key];
    let rows = run(client, sql, params).await?;
    rows.first().map(decode_row).transpose()
}

async fn find_with_keys(
    client: PrismaClient<'_>,
    sql: &str,
    keys: &[String],
) -> Result<Vec<KeyInfoRow>, KeyInfoSourceError> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let values = keys.to_vec();
    let params: &[&(dyn ToSql + Sync)] = &[&values];
    let rows = run(client, sql, params).await?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in &rows {
        decoded.push(decode_row(row)?);
    }
    Ok(decoded)
}

async fn run(
    client: PrismaClient<'_>,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Row>, KeyInfoSourceError> {
    let store = read_store(client);
    let session = store
        .session()
        .await
        .map_err(KeyInfoSourceError::Database)?;
    session
        .query(sql, params)
        .await
        .map_err(backend::<Infallible>)
        .map_err(KeyInfoSourceError::Database)
}

fn read_store(client: PrismaClient<'_>) -> &PostgresStore {
    let availability = client.availability;
    if availability.reader_unavailable.load(Ordering::SeqCst) {
        client.writer
    } else {
        client.reader
    }
}

fn decode_row(row: &Row) -> Result<KeyInfoRow, KeyInfoSourceError> {
    let document: String = row.try_get(0).map_err(backend::<Infallible>)?;
    let mut fields = decode_mapping(&document)?;
    // the key read joins the budget relation; the archive read has no budget column
    if row.columns().len() > 1 {
        let budget: Option<String> = row.try_get(1).map_err(backend::<Infallible>)?;
        let value = match budget {
            Some(text) => {
                serde_json::from_str::<JsonData>(&text).map_err(KeyInfoSourceError::Row)?
            }
            None => JsonData::Null,
        };
        fields.insert(String::from("litellm_budget_table"), value);
    }
    Ok(fields)
}

fn decode_mapping(document: &str) -> Result<KeyInfoRow, KeyInfoSourceError> {
    let value: JsonData = serde_json::from_str(document).map_err(KeyInfoSourceError::Row)?;
    let JsonData::Object(fields) = value else {
        return Err(KeyInfoSourceError::RowObject);
    };
    Ok(fields)
}
