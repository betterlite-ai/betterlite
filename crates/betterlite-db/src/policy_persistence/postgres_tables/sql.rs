use std::sync::Arc;

use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;
use betterlite_policy::row_adapter::{PolicyClause, PolicyOrder, PolicySort};
use betterlite_redis::config_sync::publish::PublishChange;
use deadpool_postgres::{Client, GenericClient as _};
use serde::de::DeserializeOwned;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use crate::auxiliary_repository::repository::{
    PrismaClient, PrismaTableRepository, TableBinding, TableError,
};
use crate::postgres_store::errors::backend;

use super::error::PostgresTableError;

#[derive(Clone)]
pub(super) struct TableStore<'db> {
    pub(super) client: Option<PrismaClient<'db>>,
    pub(super) publish: PublishChange<TableError>,
}

#[derive(Clone, Copy)]
pub(super) enum WriteMode {
    Read,
    IfChanged,
    Always,
}

pub(super) struct UpdateSpec<'a> {
    table: &'a str,
    projection: &'a str,
    filter: &'a PolicyClause,
    data: &'a PolicyClause,
}

impl<'a> UpdateSpec<'a> {
    #[must_use]
    pub(super) const fn new(
        table: &'a str,
        projection: &'a str,
        filter: &'a PolicyClause,
        data: &'a PolicyClause,
    ) -> Self {
        Self {
            table,
            projection,
            filter,
            data,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum UpdateScope {
    Single,
    Many,
}

impl<'db> TableStore<'db> {
    async fn session<B: TableBinding>(
        &self,
        binding: B,
        write: bool,
    ) -> Result<Client, PostgresTableError> {
        let repository =
            PrismaTableRepository::new(self.client, Arc::clone(&self.publish), binding);
        let access = repository.access().map_err(TableError::Database)?;
        let store = if write { access.write } else { access.read };
        let client = store.session().await.map_err(TableError::Database)?;
        Ok(client)
    }

    pub(super) async fn rows<B: TableBinding>(
        &self,
        binding: B,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        mode: WriteMode,
    ) -> Result<Vec<Row>, PostgresTableError> {
        let client = match mode {
            WriteMode::Read => self.session(binding, false).await?,
            WriteMode::IfChanged | WriteMode::Always => self.session(binding, true).await?,
        };
        let rows = client
            .query(sql, params)
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
        match mode {
            WriteMode::Read => {}
            WriteMode::IfChanged => {
                if !rows.is_empty() {
                    (self.publish)(B::NAME).await?;
                }
            }
            WriteMode::Always => (self.publish)(B::NAME).await?,
        }
        Ok(rows)
    }

    pub(super) async fn one<B: TableBinding, Stored: DeserializeOwned>(
        &self,
        binding: B,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        mode: WriteMode,
    ) -> Result<Option<Stored>, PostgresTableError> {
        let rows = self.rows(binding, sql, params, mode).await?;
        let mut decoded = decode_rows::<Stored>(&rows)?;
        Ok(decoded.pop())
    }

    pub(super) async fn update_rows<B: TableBinding>(
        &self,
        binding: B,
        spec: &UpdateSpec<'_>,
        scope: UpdateScope,
    ) -> Result<Vec<Row>, PostgresTableError> {
        let table = spec.table;
        let projection = spec.projection;
        let (where_sql, binds) = filter_clause(spec.filter, 1)?;
        let (returning, mode) = match scope {
            UpdateScope::Single => {
                if where_sql.is_empty() {
                    return Err(PostgresTableError::MissingFilter);
                }
                (format!("({projection})::text"), WriteMode::IfChanged)
            }
            UpdateScope::Many => (String::from("1"), WriteMode::Always),
        };
        let assignments = assignments_clause(spec.data)?;
        let payload = serde_json::to_string(spec.data)
            .map_err(|source| PostgresTableError::Json { source })?;
        let sql = format!(
            r#"UPDATE "{table}" AS t SET {assignments} FROM jsonb_populate_record(NULL::"{table}", $1::text::jsonb) AS r {where_sql} RETURNING {returning}"#
        );
        let params = update_params(&payload, &binds);
        self.rows(binding, &sql, &params, mode).await
    }
}

pub(super) enum BindValue {
    Text(String),
    Bool(bool),
}

impl BindValue {
    fn as_param(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Text(text) => text,
            Self::Bool(flag) => flag,
        }
    }
}

fn quoted_column(column: &str) -> Result<String, PostgresTableError> {
    let valid = !column.is_empty()
        && column
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_');
    if !valid {
        return Err(PostgresTableError::UnsupportedClause {
            clause: column.to_owned(),
        });
    }
    Ok(format!("\"{column}\""))
}

pub(super) fn insert_sql(
    table: &str,
    data: &PolicyClause,
    projection: &str,
) -> Result<String, PostgresTableError> {
    let mut columns = Vec::with_capacity(data.len());
    for column in data.keys() {
        columns.push(quoted_column(column)?);
    }
    if columns.is_empty() {
        return Err(PostgresTableError::NoColumns);
    }
    let list = columns.join(", ");
    Ok(format!(
        r#"WITH inserted AS (INSERT INTO "{table}" ({list}) SELECT {list} FROM jsonb_populate_record(NULL::"{table}", $1::text::jsonb) RETURNING *) SELECT ({projection})::text FROM inserted AS t"#
    ))
}

pub(super) fn assignments_clause(data: &PolicyClause) -> Result<String, PostgresTableError> {
    let mut parts = Vec::with_capacity(data.len());
    for column in data.keys() {
        let quoted = quoted_column(column)?;
        parts.push(format!(r#"{quoted} = r.{quoted}"#));
    }
    if parts.is_empty() {
        return Err(PostgresTableError::NoColumns);
    }
    Ok(parts.join(", "))
}

fn in_condition(
    column: &str,
    quoted: &str,
    operators: &JsonObject,
    bound: usize,
    binds: &mut Vec<BindValue>,
) -> Result<String, PostgresTableError> {
    let invalid = || PostgresTableError::UnsupportedClause {
        clause: column.to_owned(),
    };
    let mut entries = operators.iter();
    let Some((operator, value)) = entries.next() else {
        return Err(invalid());
    };
    if operator.as_str() != "in" || entries.next().is_some() {
        return Err(invalid());
    }
    let JsonValue::Array(options) = value else {
        return Err(invalid());
    };
    if options.is_empty() {
        return Ok(String::from("FALSE"));
    }
    let mut placeholders = Vec::with_capacity(options.len());
    for option in options {
        let JsonValue::String(text) = option else {
            return Err(invalid());
        };
        binds.push(BindValue::Text(text.clone()));
        let position = bound.saturating_add(binds.len());
        placeholders.push(format!("${position}"));
    }
    Ok(format!("t.{quoted} IN ({})", placeholders.join(", ")))
}

pub(super) fn filter_clause(
    filter: &PolicyClause,
    bound: usize,
) -> Result<(String, Vec<BindValue>), PostgresTableError> {
    let mut conditions = Vec::with_capacity(filter.len());
    let mut binds = Vec::new();
    for (column, value) in filter {
        let quoted = quoted_column(column)?;
        let condition = match value {
            JsonValue::String(text) => {
                binds.push(BindValue::Text(text.clone()));
                let position = bound.saturating_add(binds.len());
                format!("t.{quoted} = ${position}")
            }
            JsonValue::Bool(flag) => {
                binds.push(BindValue::Bool(*flag));
                let position = bound.saturating_add(binds.len());
                format!("t.{quoted} = ${position}")
            }
            JsonValue::Null => format!("t.{quoted} IS NULL"),
            JsonValue::Object(operators) => {
                in_condition(column, &quoted, operators, bound, &mut binds)?
            }
            JsonValue::Number(_) | JsonValue::Array(_) => {
                return Err(PostgresTableError::UnsupportedClause {
                    clause: column.clone(),
                });
            }
        };
        conditions.push(condition);
    }
    if conditions.is_empty() {
        return Ok((String::new(), binds));
    }
    Ok((format!("WHERE {}", conditions.join(" AND ")), binds))
}

pub(super) fn select_sql(
    table: &str,
    projection: &str,
    filter: &PolicyClause,
) -> Result<(String, Vec<BindValue>), PostgresTableError> {
    let (where_sql, binds) = filter_clause(filter, 0)?;
    let sql = format!(r#"SELECT ({projection})::text FROM "{table}" AS t {where_sql} LIMIT 1"#);
    Ok((sql, binds))
}

pub(super) fn order_clause(order: Option<&PolicyOrder>) -> Result<String, PostgresTableError> {
    let Some(ordering) = order else {
        return Ok(String::new());
    };
    let mut parts = Vec::with_capacity(ordering.len());
    for (column, sort) in ordering {
        let quoted = quoted_column(column)?;
        let direction = match sort {
            PolicySort::Asc => "ASC",
            PolicySort::Desc => "DESC",
        };
        parts.push(format!("t.{quoted} {direction}"));
    }
    if parts.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("ORDER BY {}", parts.join(", ")))
}

pub(super) fn bind_params(binds: &[BindValue]) -> Vec<&(dyn ToSql + Sync)> {
    let mut params: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(binds.len());
    for bind in binds {
        params.push(bind.as_param());
    }
    params
}

pub(super) fn update_params<'query>(
    payload: &'query String,
    binds: &'query [BindValue],
) -> Vec<&'query (dyn ToSql + Sync)> {
    let mut params: Vec<&'query (dyn ToSql + Sync)> =
        Vec::with_capacity(binds.len().saturating_add(1));
    params.push(payload);
    for bind in binds {
        params.push(bind.as_param());
    }
    params
}

pub(super) fn decode_rows<Stored>(rows: &[Row]) -> Result<Vec<Stored>, PostgresTableError>
where
    Stored: DeserializeOwned,
{
    let mut decoded: Vec<Stored> = Vec::with_capacity(rows.len());
    for row in rows {
        let text: String = row
            .try_get(0)
            .map_err(|source| TableError::Database(backend(source)))?;
        decoded.push(serde_json::from_str(&text).map_err(TableError::Row)?);
    }
    Ok(decoded)
}
