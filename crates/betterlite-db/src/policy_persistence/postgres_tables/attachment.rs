use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::row_adapter::{PolicyClause, PolicyOrder, PolicyTable};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::auxiliary_repository::bindings::PolicyAttachmentTable as AttachmentBinding;
use crate::auxiliary_repository::repository::{TableBinding as _, TableError};
use crate::policy_persistence::attachment_row::AttachmentRow;

use super::error::PostgresTableError;
use super::sql::{
    TableStore, assignments_clause, bind_params, decode_rows, filter_clause, insert_sql,
    order_clause, update_params,
};

const PROJECTION: &str = r#"json_build_object(
        'attachment_id', t."attachment_id",
        'policy_name', t."policy_name",
        'scope', t."scope",
        'teams', t."teams",
        'keys', t."keys",
        'models', t."models",
        'tags', t."tags",
        'priority', t."priority",
        'is_default', t."is_default",
        'created_at', to_char(t."created_at", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
        'updated_at', to_char(t."updated_at", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
        'created_by', t."created_by",
        'updated_by', t."updated_by"
    )"#;

pub struct PostgresAttachmentTable<'db> {
    pub(super) store: TableStore<'db>,
}

impl PolicyTable<AttachmentRow> for PostgresAttachmentTable<'_> {
    type Failure = PostgresTableError;

    async fn create(&self, mut data: PolicyClause) -> Result<AttachmentRow, PostgresTableError> {
        if !data.contains_key("attachment_id") {
            data.insert(
                String::from("attachment_id"),
                JsonValue::String(Uuid::new_v4().to_string()),
            );
        }
        let payload =
            serde_json::to_string(&data).map_err(|source| PostgresTableError::Json { source })?;
        let sql = insert_sql(AttachmentBinding::TABLE, &data, PROJECTION)?;
        let params: [&(dyn ToSql + Sync); 1] = [&payload];
        let rows = self
            .store
            .write_rows(AttachmentBinding, &sql, &params)
            .await?;
        let mut decoded = decode_rows::<AttachmentRow>(&rows)?;
        decoded
            .pop()
            .ok_or_else(|| PostgresTableError::Table(TableError::MissingRow))
    }

    async fn find_unique(
        &self,
        filter: PolicyClause,
    ) -> Result<Option<AttachmentRow>, PostgresTableError> {
        let (where_sql, binds) = filter_clause(&filter, 0)?;
        let sql = format!(
            r#"SELECT ({PROJECTION})::text FROM "{}" AS t {where_sql} LIMIT 1"#,
            AttachmentBinding::TABLE
        );
        let params = bind_params(&binds);
        let rows = self
            .store
            .read_rows(AttachmentBinding, &sql, &params)
            .await?;
        let mut decoded = decode_rows::<AttachmentRow>(&rows)?;
        Ok(decoded.pop())
    }

    async fn find_many(
        &self,
        filter: Option<PolicyClause>,
        order: Option<PolicyOrder>,
    ) -> Result<Vec<AttachmentRow>, PostgresTableError> {
        let (where_sql, binds) = match &filter {
            Some(clause) => filter_clause(clause, 0)?,
            None => (String::new(), Vec::new()),
        };
        let ordering = order_clause(order.as_ref())?;
        let sql = format!(
            r#"SELECT ({PROJECTION})::text FROM "{}" AS t {where_sql} {ordering}"#,
            AttachmentBinding::TABLE
        );
        let params = bind_params(&binds);
        let rows = self
            .store
            .read_rows(AttachmentBinding, &sql, &params)
            .await?;
        decode_rows::<AttachmentRow>(&rows)
    }

    async fn update(
        &self,
        filter: PolicyClause,
        data: PolicyClause,
    ) -> Result<AttachmentRow, PostgresTableError> {
        let (where_sql, binds) = filter_clause(&filter, 1)?;
        if where_sql.is_empty() {
            return Err(PostgresTableError::MissingFilter);
        }
        let assignments = assignments_clause(&data)?;
        let payload =
            serde_json::to_string(&data).map_err(|source| PostgresTableError::Json { source })?;
        let sql = format!(
            r#"UPDATE "{}" AS t SET {assignments} FROM jsonb_populate_record(NULL::"{}", $1::text::jsonb) AS r {where_sql} RETURNING ({PROJECTION})::text"#,
            AttachmentBinding::TABLE,
            AttachmentBinding::TABLE
        );
        let params = update_params(&payload, &binds);
        let rows = self
            .store
            .write_rows(AttachmentBinding, &sql, &params)
            .await?;
        let mut decoded = decode_rows::<AttachmentRow>(&rows)?;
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
            r#"UPDATE "{}" AS t SET {assignments} FROM jsonb_populate_record(NULL::"{}", $1::text::jsonb) AS r {where_sql}"#,
            AttachmentBinding::TABLE,
            AttachmentBinding::TABLE
        );
        let params = update_params(&payload, &binds);
        self.store
            .write_count(AttachmentBinding, &sql, &params)
            .await
    }

    async fn delete(
        &self,
        filter: PolicyClause,
    ) -> Result<Option<AttachmentRow>, PostgresTableError> {
        let (where_sql, binds) = filter_clause(&filter, 0)?;
        if where_sql.is_empty() {
            return Err(PostgresTableError::MissingFilter);
        }
        let sql = format!(
            r#"DELETE FROM "{}" AS t {where_sql} RETURNING ({PROJECTION})::text"#,
            AttachmentBinding::TABLE
        );
        let params = bind_params(&binds);
        let rows = self
            .store
            .write_rows(AttachmentBinding, &sql, &params)
            .await?;
        let mut decoded = decode_rows::<AttachmentRow>(&rows)?;
        Ok(decoded.pop())
    }

    async fn delete_many(&self, filter: PolicyClause) -> Result<usize, PostgresTableError> {
        let (where_sql, binds) = filter_clause(&filter, 0)?;
        let sql = format!(
            r#"DELETE FROM "{}" AS t {where_sql}"#,
            AttachmentBinding::TABLE
        );
        let params = bind_params(&binds);
        self.store
            .write_count(AttachmentBinding, &sql, &params)
            .await
    }
}
