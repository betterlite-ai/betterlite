use std::collections::BTreeMap;

use betterlite_db::auxiliary_repository::bindings::{SpendLogGuardrailIndex, SpendLogs};
use betterlite_db::auxiliary_repository::repository::TableBinding as _;
use betterlite_server_ops::tool_reports::logs::LogPagination;
use chrono::NaiveDateTime;
use tokio_postgres::{
    Row,
    types::{Json, ToSql},
};

use super::Database;
use super::handlers::UsageError;
use super::logs::{IndexRow, Spend, project};
use super::models::{UsageLogEntry, UsageLogsResponse};
use super::repository::reader;

pub(super) struct Page {
    pub(super) skip: i64,
    pub(super) take: i64,
}

impl From<LogPagination> for Page {
    fn from(value: LogPagination) -> Self {
        Self {
            skip: value.page.saturating_sub(1).saturating_mul(value.page_size),
            take: value.page_size.saturating_add(1),
        }
    }
}

pub(super) struct Filter<'query> {
    pub(super) ids: Vec<String>,
    pub(super) policy: Option<&'query str>,
    pub(super) start: Option<NaiveDateTime>,
    pub(super) end: Option<NaiveDateTime>,
}

impl Filter<'_> {
    pub(super) const fn predicate(&self) -> &'static str {
        match self.ids.as_slice() {
            [] => "cardinality($1::text[])=0",
            [_] => "guardrail_id=($1::text[])[1]",
            _ => "guardrail_id=ANY($1::text[])",
        }
    }
}

pub(super) async fn logs(
    db: &Database,
    filter: &Filter<'_>,
    action: Option<&str>,
    output: &mut UsageLogsResponse,
) -> Result<(), UsageError> {
    let page = Page::from(LogPagination {
        page: output.page,
        page_size: output.page_size,
    });
    let guardrails = filter.predicate();
    let source = format!(
        r#"FROM "{}" WHERE {guardrails} AND ($2::text IS NULL OR policy_id=$2)
        AND ($3::timestamp IS NULL OR start_time >= $3) AND ($4::timestamp IS NULL OR start_time <= $4)"#,
        SpendLogGuardrailIndex::TABLE
    );
    let sql = format!(
        "SELECT request_id,guardrail_id {source} ORDER BY start_time DESC OFFSET $5 LIMIT $6"
    );
    let client = reader(db, SpendLogGuardrailIndex).await?;
    let params: [&(dyn ToSql + Sync); 4] =
        [&filter.ids, &filter.policy, &filter.start, &filter.end];
    let mut paginated = params.to_vec();
    paginated.extend_from_slice(&[&page.skip, &page.take]);
    let mut rows = client.query(&sql, &paginated).await?;
    output.total = client
        .query_one(&format!("SELECT count(*) {source}"), &params)
        .await?
        .try_get(0)?;
    drop(client);
    rows.truncate(usize::try_from(output.page_size)?);
    output.logs = entries(db, rows, action).await?;
    Ok(())
}

async fn entries(
    db: &Database,
    rows: Vec<Row>,
    action: Option<&str>,
) -> Result<Vec<UsageLogEntry>, UsageError> {
    let mut index = Vec::new();
    for row in rows {
        index.push(IndexRow {
            request_id: row.try_get(0)?,
            guardrail_id: row.try_get(1)?,
        });
    }
    if index.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = index.iter().map(|row| row.request_id.as_str()).collect();
    Ok(project(&index, &spends(db, &ids).await?, action))
}

async fn spends(db: &Database, ids: &[&str]) -> Result<BTreeMap<String, Spend>, UsageError> {
    let sql = format!(
        r#"SELECT request_id,"startTime",model,metadata #>> '{{}}',messages,proxy_server_request,response
        FROM "{}" WHERE request_id=ANY($1)"#,
        SpendLogs::TABLE
    );
    let client = reader(db, SpendLogs).await?;
    let mut result = BTreeMap::new();
    for row in client.query(&sql, &[&ids]).await? {
        let field = |column: usize| {
            row.try_get::<_, Option<Json<_>>>(column)
                .map(|value| value.map(|json| json.0))
        };
        result.insert(
            row.try_get(0)?,
            Spend {
                start: row.try_get(1)?,
                model: row.try_get(2)?,
                metadata: row.try_get(3)?,
                messages: field(4)?,
                request: field(5)?,
                response: field(6)?,
            },
        );
    }
    Ok(result)
}
