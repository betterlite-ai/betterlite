use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::row_adapter::{PolicyClause, PolicyOrder, PolicyRow, PolicyTable};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::auxiliary_repository::bindings::PolicyTable as PolicyBinding;
use crate::auxiliary_repository::repository::{TableBinding as _, TableError};

use super::error::PostgresTableError;
use super::sql::{
    TableStore, WriteMode, assignments_clause, bind_params, decode_rows, filter_clause, insert_sql,
    order_clause, select_sql, update_params,
};

const PROJECTION: &str = r#"json_build_object(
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

pub struct PostgresPolicyTable<'db> {
    pub(super) store: TableStore<'db>,
}

impl PolicyTable<PolicyRow> for PostgresPolicyTable<'_> {
    type Failure = PostgresTableError;

    async fn create(&self, mut data: PolicyClause) -> Result<PolicyRow, PostgresTableError> {
        if !data.contains_key("policy_id") {
            data.insert(
                String::from("policy_id"),
                JsonValue::String(Uuid::new_v4().to_string()),
            );
        }
        let payload =
            serde_json::to_string(&data).map_err(|source| PostgresTableError::Json { source })?;
        let sql = insert_sql(PolicyBinding::TABLE, &data, PROJECTION)?;
        let params: [&(dyn ToSql + Sync); 1] = [&payload];
        let rows = self
            .store
            .rows(PolicyBinding, &sql, &params, WriteMode::IfChanged)
            .await?;
        let mut decoded = decode_rows::<PolicyRow>(&rows)?;
        decoded
            .pop()
            .ok_or_else(|| PostgresTableError::Table(TableError::MissingRow))
    }

    async fn find_unique(
        &self,
        filter: PolicyClause,
    ) -> Result<Option<PolicyRow>, PostgresTableError> {
        let (sql, binds) = select_sql(PolicyBinding::TABLE, PROJECTION, &filter)?;
        let params = bind_params(&binds);
        self.store
            .one::<_, PolicyRow>(PolicyBinding, &sql, &params, WriteMode::Read)
            .await
    }

    async fn find_many(
        &self,
        filter: Option<PolicyClause>,
        order: Option<PolicyOrder>,
    ) -> Result<Vec<PolicyRow>, PostgresTableError> {
        let (where_sql, binds) = match &filter {
            Some(clause) => filter_clause(clause, 0)?,
            None => (String::new(), Vec::new()),
        };
        let ordering = order_clause(order.as_ref())?;
        let sql = format!(
            r#"SELECT ({PROJECTION})::text FROM "{}" AS t {where_sql} {ordering}"#,
            PolicyBinding::TABLE
        );
        let params = bind_params(&binds);
        let rows = self
            .store
            .rows(PolicyBinding, &sql, &params, WriteMode::Read)
            .await?;
        decode_rows::<PolicyRow>(&rows)
    }

    async fn update(
        &self,
        filter: PolicyClause,
        data: PolicyClause,
    ) -> Result<PolicyRow, PostgresTableError> {
        let (where_sql, binds) = filter_clause(&filter, 1)?;
        if where_sql.is_empty() {
            return Err(PostgresTableError::MissingFilter);
        }
        let assignments = assignments_clause(&data)?;
        let payload =
            serde_json::to_string(&data).map_err(|source| PostgresTableError::Json { source })?;
        let sql = format!(
            r#"UPDATE "{}" AS t SET {assignments} FROM jsonb_populate_record(NULL::"{}", $1::text::jsonb) AS r {where_sql} RETURNING ({PROJECTION})::text"#,
            PolicyBinding::TABLE,
            PolicyBinding::TABLE
        );
        let params = update_params(&payload, &binds);
        let rows = self
            .store
            .rows(PolicyBinding, &sql, &params, WriteMode::IfChanged)
            .await?;
        let mut decoded = decode_rows::<PolicyRow>(&rows)?;
        decoded
            .pop()
            .ok_or_else(|| PostgresTableError::Table(TableError::MissingRow))
    }

    async fn update_many(
        &self,
        filter: PolicyClause,
        data: PolicyClause,
    ) -> Result<usize, PostgresTableError> {
        let (where_sql, binds) = filter_clause(&filter, 1)?;
        let assignments = assignments_clause(&data)?;
        let payload =
            serde_json::to_string(&data).map_err(|source| PostgresTableError::Json { source })?;
        let sql = format!(
            r#"UPDATE "{}" AS t SET {assignments} FROM jsonb_populate_record(NULL::"{}", $1::text::jsonb) AS r {where_sql} RETURNING 1"#,
            PolicyBinding::TABLE,
            PolicyBinding::TABLE
        );
        let params = update_params(&payload, &binds);
        let rows = self
            .store
            .rows(PolicyBinding, &sql, &params, WriteMode::Always)
            .await?;
        Ok(rows.len())
    }

    async fn delete(&self, filter: PolicyClause) -> Result<Option<PolicyRow>, PostgresTableError> {
        let (where_sql, binds) = filter_clause(&filter, 0)?;
        if where_sql.is_empty() {
            return Err(PostgresTableError::MissingFilter);
        }
        let sql = format!(
            r#"DELETE FROM "{}" AS t {where_sql} RETURNING ({PROJECTION})::text"#,
            PolicyBinding::TABLE
        );
        let params = bind_params(&binds);
        self.store
            .one::<_, PolicyRow>(PolicyBinding, &sql, &params, WriteMode::IfChanged)
            .await
    }

    async fn delete_many(&self, filter: PolicyClause) -> Result<usize, PostgresTableError> {
        let (where_sql, binds) = filter_clause(&filter, 0)?;
        let sql = format!(
            r#"DELETE FROM "{}" AS t {where_sql} RETURNING 1"#,
            PolicyBinding::TABLE
        );
        let params = bind_params(&binds);
        let rows = self
            .store
            .rows(PolicyBinding, &sql, &params, WriteMode::Always)
            .await?;
        Ok(rows.len())
    }
}
