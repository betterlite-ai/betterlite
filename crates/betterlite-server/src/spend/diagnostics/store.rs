use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use super::rows::{DeploymentExceptionRow, EndUserSpendRow, ExceptionRow};

// get_global_activity_exceptions_per_deployment: only 429 logs, grouped by deployment and UTC day
const DEPLOYMENT_EXCEPTIONS_SQL: &str = r#"
SELECT
    api_base,
    date_trunc('day', "startTime")::date AS date,
    COUNT(*) AS num_rate_limit_exceptions
FROM "LiteLLM_ErrorLogs"
WHERE "startTime" >= ($1::timestamptz AT TIME ZONE 'UTC')
    AND "startTime" < (($2::timestamptz + INTERVAL '1 day') AT TIME ZONE 'UTC')
    AND model_group = $3
    AND status_code = '429'
GROUP BY api_base, date_trunc('day', "startTime")
ORDER BY date
"#;

// get_global_activity_exceptions: the same window without the deployment group
const EXCEPTIONS_SQL: &str = r#"
SELECT
    date_trunc('day', "startTime")::date AS date,
    COUNT(*) AS num_rate_limit_exceptions
FROM "LiteLLM_ErrorLogs"
WHERE "startTime" >= ($1::timestamptz AT TIME ZONE 'UTC')
    AND "startTime" < (($2::timestamptz + INTERVAL '1 day') AT TIME ZONE 'UTC')
    AND model_group = $3
    AND status_code = '429'
GROUP BY date_trunc('day', "startTime")
ORDER BY date
"#;

const ALL_END_USERS_SQL: &str = r#"SELECT DISTINCT end_user FROM "LiteLLM_SpendLogs""#;

// global_spend_end_users: top 100 by numeric spend, filtered by the exact api_key when one is given
const END_USER_SPEND_SQL: &str = r#"
SELECT end_user, COUNT(*) AS total_count, SUM(spend)::text AS total_spend
FROM "LiteLLM_SpendLogs"
WHERE "startTime" >= ($1::timestamptz AT TIME ZONE 'UTC')
    AND "startTime" < ($2::timestamptz AT TIME ZONE 'UTC')
    AND (CASE WHEN $3::TEXT IS NULL THEN TRUE ELSE api_key = $3 END)
GROUP BY end_user
ORDER BY SUM(spend) DESC
LIMIT 100
"#;

const RESET_KEY_SPENDS_SQL: &str = r#"UPDATE "LiteLLM_VerificationToken" SET spend = 0"#;
const RESET_TEAM_SPENDS_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" SET spend = 0"#;

// is_materialized_global_spend_view reads the catalog row, and an empty result means the relation is missing
const VIEW_RELKIND_SQL: &str =
    "SELECT relname, relkind::text AS relkind FROM pg_class WHERE relname = 'MonthlyGlobalSpend'";

// the chart window and required model group bound as $1, $2 and $3
#[derive(Clone, Debug)]
pub struct ChartRequest<'request> {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub model_group: &'request str,
}

// the end-user window bound as $1 and $2 and the optional literal api_key as $3
#[derive(Clone)]
pub struct EndUserSpendRequest<'request> {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub api_key: Option<&'request str>,
}

// the request types know their $1, $2 and $3 binds, in order
trait QueryParameters {
    fn parameters(&self) -> [&(dyn ToSql + Sync); 3];
}

impl QueryParameters for ChartRequest<'_> {
    fn parameters(&self) -> [&(dyn ToSql + Sync); 3] {
        [&self.start, &self.end, &self.model_group]
    }
}

impl QueryParameters for EndUserSpendRequest<'_> {
    fn parameters(&self) -> [&(dyn ToSql + Sync); 3] {
        [&self.start, &self.end, &self.api_key]
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DiagnosticsStoreError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("the {column} column is not a decimal: {source}")]
    Amount {
        column: &'static str,
        source: rust_decimal::Error,
    },
}

#[async_trait]
pub trait DiagnosticsStore: Send + Sync {
    async fn deployment_exceptions(
        &self,
        request: ChartRequest<'_>,
    ) -> Result<Option<Vec<DeploymentExceptionRow>>, DiagnosticsStoreError>;

    async fn exceptions(
        &self,
        request: ChartRequest<'_>,
    ) -> Result<Option<Vec<ExceptionRow>>, DiagnosticsStoreError>;

    async fn all_end_users(&self) -> Result<Option<Vec<Option<String>>>, DiagnosticsStoreError>;

    async fn end_user_spend(
        &self,
        request: EndUserSpendRequest<'_>,
    ) -> Result<Vec<EndUserSpendRow>, DiagnosticsStoreError>;

    async fn reset_key_spends(&self) -> Result<(), DiagnosticsStoreError>;

    async fn reset_team_spends(&self) -> Result<(), DiagnosticsStoreError>;

    async fn monthly_global_spend_relkind(&self) -> Result<Option<String>, DiagnosticsStoreError>;
}

pub struct PostgresDiagnosticsStore {
    pub store: Arc<PostgresStore>,
}

impl PostgresDiagnosticsStore {
    async fn fetch(
        &self,
        sql: &'static str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, DiagnosticsStoreError> {
        let client = self.store.session().await?;
        client
            .query(sql, parameters)
            .await
            .map_err(|source| DiagnosticsStoreError::Database(backend(source)))
    }

    async fn execute(&self, sql: &'static str) -> Result<(), DiagnosticsStoreError> {
        let client = self.store.session().await?;
        client
            .batch_execute(sql)
            .await
            .map_err(|source| DiagnosticsStoreError::Database(backend(source)))
    }

    // Prisma's query_raw answers a list, so an empty selection is still Some(empty), never None
    async fn decoded<T, Q>(&self, query: &Q) -> Result<Option<Vec<T>>, DiagnosticsStoreError>
    where
        T: ChartRow,
        Q: QueryParameters + Sync,
    {
        let rows = self.fetch(T::SQL, &query.parameters()).await?;
        let mut values = Vec::with_capacity(rows.len());
        for row in &rows {
            values.push(T::decode(row)?);
        }
        Ok(Some(values))
    }
}

// Postgres prints some double sums in exponent notation, which Decimal::from_str refuses
fn spend_amount(row: &Row, column: &'static str) -> Result<Option<Decimal>, DiagnosticsStoreError> {
    let stored: Option<String> = row.try_get(column).map_err(backend)?;
    let Some(digits) = stored else {
        return Ok(None);
    };
    let parsed = if digits.contains(['e', 'E']) {
        Decimal::from_scientific(&digits)
    } else {
        digits.parse::<Decimal>()
    };
    parsed
        .map(Some)
        .map_err(|source| DiagnosticsStoreError::Amount { column, source })
}

// each row type names the query that produces it and decodes one row of that result
trait ChartRow: Sized {
    const SQL: &'static str;

    fn decode(row: &Row) -> Result<Self, DiagnosticsStoreError>;
}

impl ChartRow for DeploymentExceptionRow {
    const SQL: &'static str = DEPLOYMENT_EXCEPTIONS_SQL;

    fn decode(row: &Row) -> Result<Self, DiagnosticsStoreError> {
        Ok(Self {
            api_base: row.try_get("api_base").map_err(backend)?,
            date: row.try_get("date").map_err(backend)?,
            num_rate_limit_exceptions: row.try_get("num_rate_limit_exceptions").map_err(backend)?,
        })
    }
}

impl ChartRow for ExceptionRow {
    const SQL: &'static str = EXCEPTIONS_SQL;

    fn decode(row: &Row) -> Result<Self, DiagnosticsStoreError> {
        Ok(Self {
            date: row.try_get("date").map_err(backend)?,
            num_rate_limit_exceptions: row.try_get("num_rate_limit_exceptions").map_err(backend)?,
        })
    }
}

impl ChartRow for EndUserSpendRow {
    const SQL: &'static str = END_USER_SPEND_SQL;

    fn decode(row: &Row) -> Result<Self, DiagnosticsStoreError> {
        Ok(Self {
            end_user: row.try_get("end_user").map_err(backend)?,
            total_count: row.try_get("total_count").map_err(backend)?,
            total_spend: spend_amount(row, "total_spend")?,
        })
    }
}

#[async_trait]
impl DiagnosticsStore for PostgresDiagnosticsStore {
    async fn deployment_exceptions(
        &self,
        request: ChartRequest<'_>,
    ) -> Result<Option<Vec<DeploymentExceptionRow>>, DiagnosticsStoreError> {
        self.decoded::<DeploymentExceptionRow, _>(&request).await
    }

    async fn exceptions(
        &self,
        request: ChartRequest<'_>,
    ) -> Result<Option<Vec<ExceptionRow>>, DiagnosticsStoreError> {
        self.decoded::<ExceptionRow, _>(&request).await
    }

    async fn all_end_users(&self) -> Result<Option<Vec<Option<String>>>, DiagnosticsStoreError> {
        let rows = self.fetch(ALL_END_USERS_SQL, &[]).await?;
        let mut end_users = Vec::with_capacity(rows.len());
        for row in &rows {
            end_users.push(row.try_get("end_user").map_err(backend)?);
        }
        Ok(Some(end_users))
    }

    async fn end_user_spend(
        &self,
        request: EndUserSpendRequest<'_>,
    ) -> Result<Vec<EndUserSpendRow>, DiagnosticsStoreError> {
        let rows = self.decoded::<EndUserSpendRow, _>(&request).await?;
        Ok(rows.unwrap_or_default())
    }

    async fn reset_key_spends(&self) -> Result<(), DiagnosticsStoreError> {
        self.execute(RESET_KEY_SPENDS_SQL).await
    }

    async fn reset_team_spends(&self) -> Result<(), DiagnosticsStoreError> {
        self.execute(RESET_TEAM_SPENDS_SQL).await
    }

    async fn monthly_global_spend_relkind(&self) -> Result<Option<String>, DiagnosticsStoreError> {
        let rows = self.fetch(VIEW_RELKIND_SQL, &[]).await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let relkind: String = row.try_get("relkind").map_err(backend)?;
        Ok(Some(relkind))
    }
}
