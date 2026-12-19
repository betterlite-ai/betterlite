use std::marker::PhantomData;

use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicyRow, PolicySort, PolicyTable, PolicyTableSource,
    PolicyVersionSourceRow, PolicyVersionTableSource,
};
use deadpool_postgres::{GenericClient as _, Pool, PoolError};
use serde::de::DeserializeOwned;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

const POLICY_ROW_JSON: &str = r#"json_build_object(
        'policy_id', t."policy_id",
        'policy_name', t."policy_name",
        'version_number', t."version_number",
        'version_status', t."version_status",
        'parent_version_id', t."parent_version_id",
        'is_latest', t."is_latest",
        'published_at', to_char(t."published_at", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
        'production_at', to_char(t."production_at", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
        'inherit', t."inherit",
        'description', t."description",
        'guardrails_add', t."guardrails_add",
        'guardrails_remove', t."guardrails_remove",
        'condition', t."condition",
        'pipeline', t."pipeline",
        'created_at', to_char(t."created_at", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
        'updated_at', to_char(t."updated_at", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
        'created_by', t."created_by",
        'updated_by', t."updated_by"
    )"#;

const SOURCE_ROW_JSON: &str = r#"json_build_object(
        'policy_id', t."policy_id",
        'policy_name', t."policy_name",
        'version_number', t."version_number",
        'inherit', t."inherit",
        'description', t."description",
        'guardrails_add', t."guardrails_add",
        'guardrails_remove', t."guardrails_remove",
        'condition', t."condition",
        'pipeline', t."pipeline"
    )"#;

const INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_PolicyTable" SELECT * FROM jsonb_populate_record(NULL::"LiteLLM_PolicyTable", $1::text::jsonb) RETURNING "policy_id""#;

#[derive(Debug, thiserror::Error)]
pub enum SqlFailure {
    #[error("the connection pool could not hand out a session")]
    Pool(#[from] PoolError),
    #[error("the database statement failed")]
    Database(#[from] tokio_postgres::Error),
    #[error("the statement returned no row")]
    MissingRow,
    #[error("the row does not encode or decode")]
    Json(#[from] serde_json::Error),
    #[error("the statement carries a value the test table cannot bind")]
    Unsupported,
}

// The rows live in the migrated LiteLLM_PolicyTable, so a statement failure is a real driver error
#[derive(Clone)]
pub struct TestPolicyTables {
    pub pool: Pool,
}

pub struct SqlTable<Row> {
    pool: Pool,
    row_json: &'static str,
    row: PhantomData<fn() -> Row>,
}

impl PolicyTableSource for TestPolicyTables {
    type Table = SqlTable<PolicyRow>;

    fn policy_table(&self) -> Self::Table {
        SqlTable {
            pool: self.pool.clone(),
            row_json: POLICY_ROW_JSON,
            row: PhantomData,
        }
    }
}

impl PolicyVersionTableSource for TestPolicyTables {
    type Table = SqlTable<PolicyVersionSourceRow>;

    fn policy_version_source_table(&self) -> Self::Table {
        SqlTable {
            pool: self.pool.clone(),
            row_json: SOURCE_ROW_JSON,
            row: PhantomData,
        }
    }
}

impl<Row> PolicyTable<Row> for SqlTable<Row>
where
    Row: DeserializeOwned + Send + 'static,
{
    type Failure = SqlFailure;

    async fn create(&self, mut data: PolicyClause) -> Result<Row, SqlFailure> {
        // Prisma applies the column default for a field the caller omitted
        if !data.contains_key("condition") {
            data.insert(
                String::from("condition"),
                JsonValue::Object(JsonObject::new()),
            );
        }
        if !data.contains_key("policy_id") {
            data.insert(
                String::from("policy_id"),
                JsonValue::String(Uuid::new_v4().to_string()),
            );
        }
        let payload = serde_json::to_string(&data)?;
        let client = self.pool.get().await?;
        let inserted = client.query_one(INSERT_SQL, &[&payload]).await?;
        let policy_id: String = inserted.try_get(0)?;
        let filter =
            PolicyClause::from([(String::from("policy_id"), JsonValue::String(policy_id))]);
        self.find_unique(filter)
            .await?
            .ok_or(SqlFailure::MissingRow)
    }

    async fn find_unique(&self, filter: PolicyClause) -> Result<Option<Row>, SqlFailure> {
        let (where_sql, binds) = filter_sql(&filter, 0)?;
        let sql = format!(
            r#"SELECT ({})::text FROM "LiteLLM_PolicyTable" AS t {where_sql} LIMIT 1"#,
            self.row_json
        );
        let mut rows = self.run_select(&sql, &binds).await?;
        Ok(rows.pop())
    }

    async fn find_many(
        &self,
        filter: Option<PolicyClause>,
        order: Option<PolicyOrder>,
    ) -> Result<Vec<Row>, SqlFailure> {
        let (where_sql, binds) = match &filter {
            Some(clause) => filter_sql(clause, 0)?,
            None => (String::new(), Vec::new()),
        };
        let ordering = order_sql(order.as_ref());
        let sql = format!(
            r#"SELECT ({})::text FROM "LiteLLM_PolicyTable" AS t {where_sql} {ordering}"#,
            self.row_json
        );
        self.run_select(&sql, &binds).await
    }

    async fn update(&self, filter: PolicyClause, data: PolicyClause) -> Result<Row, SqlFailure> {
        self.execute_update(&filter, &data).await?;
        self.find_unique(filter)
            .await?
            .ok_or(SqlFailure::MissingRow)
    }

    async fn update_many(
        &self,
        filter: PolicyClause,
        data: PolicyClause,
    ) -> Result<usize, SqlFailure> {
        let affected = self.execute_update(&filter, &data).await?;
        Ok(usize::try_from(affected).unwrap_or(usize::MAX))
    }

    async fn delete(&self, filter: PolicyClause) -> Result<Option<Row>, SqlFailure> {
        let found = self.find_unique(filter.clone()).await?;
        if found.is_none() {
            return Ok(None);
        }
        self.execute_delete(&filter).await?;
        Ok(found)
    }

    async fn delete_many(&self, filter: PolicyClause) -> Result<usize, SqlFailure> {
        let affected = self.execute_delete(&filter).await?;
        Ok(usize::try_from(affected).unwrap_or(usize::MAX))
    }
}

impl<Row> SqlTable<Row> {
    async fn run_select(&self, sql: &str, binds: &[String]) -> Result<Vec<Row>, SqlFailure>
    where
        Row: DeserializeOwned,
    {
        let params = parameters(binds);
        let client = self.pool.get().await?;
        let rows = client.query(sql, &params).await?;
        let mut decoded = Vec::new();
        for row in rows {
            let text: String = row.try_get(0)?;
            decoded.push(serde_json::from_str(&text)?);
        }
        Ok(decoded)
    }

    async fn execute_update(
        &self,
        filter: &PolicyClause,
        data: &PolicyClause,
    ) -> Result<u64, SqlFailure> {
        let (where_sql, binds) = filter_sql(filter, 1)?;
        if where_sql.is_empty() {
            return Err(SqlFailure::Unsupported);
        }
        let assignments = assignments(data);
        if assignments.is_empty() {
            return Err(SqlFailure::Unsupported);
        }
        let payload = serde_json::to_string(data)?;
        let sql = format!(
            r#"UPDATE "LiteLLM_PolicyTable" AS t SET {assignments} FROM jsonb_populate_record(NULL::"LiteLLM_PolicyTable", $1::text::jsonb) AS r {where_sql}"#
        );
        let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
        params.push(&payload);
        for text in &binds {
            params.push(text);
        }
        let client = self.pool.get().await?;
        Ok(client.execute(&sql, &params).await?)
    }

    async fn execute_delete(&self, filter: &PolicyClause) -> Result<u64, SqlFailure> {
        let (where_sql, binds) = filter_sql(filter, 0)?;
        if where_sql.is_empty() {
            return Err(SqlFailure::Unsupported);
        }
        let sql = format!(r#"DELETE FROM "LiteLLM_PolicyTable" AS t {where_sql}"#);
        let params = parameters(&binds);
        let client = self.pool.get().await?;
        Ok(client.execute(&sql, &params).await?)
    }
}

fn parameters(binds: &[String]) -> Vec<&(dyn ToSql + Sync)> {
    let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
    for text in binds {
        params.push(text);
    }
    params
}

fn filter_sql(filter: &PolicyClause, bound: usize) -> Result<(String, Vec<String>), SqlFailure> {
    let mut conditions = Vec::new();
    let mut binds: Vec<String> = Vec::new();
    for (column, value) in filter {
        let JsonValue::String(text) = value else {
            return Err(SqlFailure::Unsupported);
        };
        binds.push(text.clone());
        let position = bound.saturating_add(binds.len());
        conditions.push(format!(r#"t."{column}" = ${position}"#));
    }
    if conditions.is_empty() {
        return Ok((String::new(), binds));
    }
    Ok((format!("WHERE {}", conditions.join(" AND ")), binds))
}

fn assignments(data: &PolicyClause) -> String {
    let mut parts = Vec::new();
    for column in data.keys() {
        parts.push(format!(r#""{column}" = r."{column}""#));
    }
    parts.join(", ")
}

fn order_sql(order: Option<&PolicyOrder>) -> String {
    let Some(ordering) = order else {
        return String::new();
    };
    let mut parts = Vec::new();
    for (column, sort) in ordering {
        let direction = match sort {
            PolicySort::Asc => "ASC",
            PolicySort::Desc => "DESC",
        };
        parts.push(format!(r#"t."{column}" {direction}"#));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("ORDER BY {}", parts.join(", "))
}
