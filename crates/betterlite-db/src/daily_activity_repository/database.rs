pub mod find;

use super::rows::records::{
    DeletedVerificationTokenRow, VerificationTokenRow, deleted_verification_token_row,
    verification_token_row,
};
use super::rows::{DatabaseRow, RowError};
use crate::daily_activity_contracts::identifiers::DailyActivityTable;
use crate::daily_activity_contracts::{DailyActivityRow, SqlParameter, SqlQuery};
use crate::database_replica::stores::RoutedStores;
use crate::key_attribution::metadata::KeyMetadata;
use crate::key_attribution::queries::{ACTIVE_TOKEN_DIGEST_SQL, DELETED_TOKEN_DIGEST_SQL};
use crate::key_attribution::rows::{digest_keys, token_metadata, token_values};
use crate::postgres_store::diagnostics::PoolFailure;
use crate::postgres_store::errors::{DbError, backend};
use deadpool_postgres::Client;
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::pin::Pin;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

const ACTIVE_TOKENS_SQL: &str = "SELECT token, key_alias, team_id, user_id, metadata::text AS metadata FROM \"LiteLLM_VerificationToken\" WHERE token = ANY($1)";
const DELETED_TOKENS_SQL: &str = "SELECT token, key_alias, team_id, user_id, metadata::text AS metadata, deleted_at FROM \"LiteLLM_DeletedVerificationToken\" WHERE token = ANY($1)";

pub type DatabaseFuture<'database, T> =
    Pin<Box<dyn Future<Output = Result<T, DbError<RowError>>> + Send + 'database>>;

type CountFuture<'database> = DatabaseFuture<'database, i64>;
type TokenFuture<'database, T> = DatabaseFuture<'database, Vec<T>>;

pub trait DailyActivityDatabase: Send + Sync {
    fn query_raw<'database>(
        &'database self,
        query: &'database SqlQuery,
    ) -> DatabaseFuture<'database, Option<Vec<DatabaseRow>>>;

    fn active_tokens<'database>(
        &'database self,
        tokens: &'database [String],
    ) -> DatabaseFuture<'database, Vec<VerificationTokenRow>>;

    fn deleted_tokens<'database>(
        &'database self,
        tokens: &'database [String],
    ) -> DatabaseFuture<'database, Vec<DeletedVerificationTokenRow>>;

    fn count_daily<'database>(
        &'database self,
        table: DailyActivityTable,
        predicate: &'database SqlQuery,
    ) -> DatabaseFuture<'database, i64>;

    fn find_daily<'database>(
        &'database self,
        table: DailyActivityTable,
        predicate: &'database SqlQuery,
        skip: i64,
        take: i64,
    ) -> DatabaseFuture<'database, Vec<DailyActivityRow>>;
}

pub struct PostgresDailyActivityDatabase<'client> {
    pub writer: &'client Client,
    pub reader: Option<&'client Client>,
}

// A caller can lend an existing session or let each query check out its current read target.
pub trait ActivitySource: Send + Sync {
    type Session: Borrow<Client> + Send + Sync;

    fn read_session(&self)
    -> impl Future<Output = Result<Self::Session, DbError<RowError>>> + Send;
}

impl<'client> ActivitySource for PostgresDailyActivityDatabase<'client> {
    type Session = &'client Client;

    fn read_session(
        &self,
    ) -> impl Future<Output = Result<Self::Session, DbError<RowError>>> + Send {
        ready(Ok(self.reader.unwrap_or(self.writer)))
    }
}

impl ActivitySource for RoutedStores {
    type Session = Client;

    async fn read_session(&self) -> Result<Client, DbError<RowError>> {
        let pool = self
            .read_target()
            .pool
            .as_ref()
            .ok_or(DbError::NoDbConnected)?;
        pool.get().await.map_err(|driver| DbError::Pool {
            source: PoolFailure { driver },
        })
    }
}

impl<Source: ActivitySource> DailyActivityDatabase for Source {
    fn query_raw<'database>(
        &'database self,
        query: &'database SqlQuery,
    ) -> DatabaseFuture<'database, Option<Vec<DatabaseRow>>> {
        Box::pin(async move {
            let params = bind_params(&query.params);
            let session = self.read_session().await?;
            let client: &Client = session.borrow();
            let rows = client
                .query(query.sql.as_str(), &params)
                .await
                .map_err(backend)?;
            let decoded = rows
                .iter()
                .map(|row| {
                    DatabaseRow::decode(row).map_err(|source| DbError::InvalidRecord { source })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(decoded))
        })
    }

    fn active_tokens<'database>(
        &'database self,
        tokens: &'database [String],
    ) -> TokenFuture<'database, VerificationTokenRow> {
        Box::pin(async move { decode_tokens(&token_rows(self, tokens, ACTIVE_TOKENS_SQL).await?) })
    }

    fn deleted_tokens<'database>(
        &'database self,
        tokens: &'database [String],
    ) -> TokenFuture<'database, DeletedVerificationTokenRow> {
        Box::pin(async move {
            decode_deleted_tokens(&token_rows(self, tokens, DELETED_TOKENS_SQL).await?)
        })
    }

    fn count_daily<'database>(
        &'database self,
        table: DailyActivityTable,
        predicate: &'database SqlQuery,
    ) -> CountFuture<'database> {
        Box::pin(async move {
            let session = self.read_session().await?;
            count_daily_query(session.borrow(), table, predicate).await
        })
    }

    fn find_daily<'database>(
        &'database self,
        table: DailyActivityTable,
        predicate: &'database SqlQuery,
        skip: i64,
        take: i64,
    ) -> DatabaseFuture<'database, Vec<DailyActivityRow>> {
        Box::pin(async move {
            let session = self.read_session().await?;
            find::find_daily_query(session.borrow(), table, predicate, skip, take).await
        })
    }
}

async fn count_daily_query(
    client: &Client,
    table: DailyActivityTable,
    predicate: &SqlQuery,
) -> Result<i64, DbError<RowError>> {
    let relation = table.metadata().relation;
    let sql = format!(
        "SELECT COUNT(*)::bigint FROM \"{relation}\" WHERE {}",
        predicate.sql
    );
    let params = bind_params(&predicate.params);
    let row = client
        .query_one(sql.as_str(), &params)
        .await
        .map_err(backend)?;
    row.try_get::<_, i64>(0).map_err(backend)
}

pub async fn recover_token_digests<Source>(
    database: &Source,
    keys: &BTreeSet<String>,
    evidence: &mut BTreeMap<String, KeyMetadata>,
) where
    Source: ActivitySource,
{
    let mut wanted = digest_keys(keys);
    for sql in [ACTIVE_TOKEN_DIGEST_SQL, DELETED_TOKEN_DIGEST_SQL] {
        // A deleted token can fill a gap, but never replace an active token.
        wanted.retain(|key| !evidence.contains_key(key));
        let tokens: Vec<_> = wanted.iter().map(String::as_str).collect();
        let result = token_rows(database, &tokens, sql).await.and_then(|rows| {
            rows.iter()
                .map(token_values)
                .collect::<Result<Vec<_>, _>>()
                .map_err(backend)
        });
        match result {
            Ok(rows) => evidence.extend(token_metadata(&rows, &wanted)),
            Err(error) => tracing::warn!(%error, "could not recover daily key digests"),
        }
    }
}

async fn token_rows<Source, Token>(
    database: &Source,
    tokens: &[Token],
    sql: &'static str,
) -> Result<Vec<Row>, DbError<RowError>>
where
    Source: ActivitySource,
    Token: ToSql + Sync,
{
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let session = database.read_session().await?;
    let client: &Client = session.borrow();
    client.query(sql, &[&tokens]).await.map_err(backend)
}

fn decode_tokens(rows: &[Row]) -> Result<Vec<VerificationTokenRow>, DbError<RowError>> {
    rows.iter()
        .map(|row| verification_token_row(row).map_err(|source| DbError::InvalidRecord { source }))
        .collect()
}

fn decode_deleted_tokens(
    rows: &[Row],
) -> Result<Vec<DeletedVerificationTokenRow>, DbError<RowError>> {
    rows.iter()
        .map(|row| {
            deleted_verification_token_row(row).map_err(|source| DbError::InvalidRecord { source })
        })
        .collect()
}

fn bind_params(parameters: &[SqlParameter]) -> Vec<&(dyn ToSql + Sync)> {
    let mut binds: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(parameters.len());
    for parameter in parameters {
        match parameter {
            SqlParameter::Text(value) => binds.push(value),
            SqlParameter::Texts(values) => binds.push(values),
            SqlParameter::Integer(value) => binds.push(value),
        }
    }
    binds
}
