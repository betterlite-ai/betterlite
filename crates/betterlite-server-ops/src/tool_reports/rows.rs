use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use tokio_postgres::Client;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use betterlite_db::budget_permission_rows::JsonData;

use crate::tool_reports::days::SpendWindow;
use crate::tool_reports::decode::decode_stored_snippet;
use crate::tool_reports::error::ToolReportError;

pub const TOP_TOOL_LIMIT: i64 = 100;

const TOP_TOOLS_SQL: &str = r#"SELECT entry."tool_name", SUM(entry."spend")::numeric::text, SUM(entry."total_tokens")::bigint, SUM(entry."request_count")::bigint FROM "LiteLLM_DailyToolSpend" AS entry WHERE entry."date" >= $1 AND entry."date" <= $2 GROUP BY entry."tool_name" ORDER BY SUM(entry."spend") DESC, entry."tool_name" LIMIT $3"#;
const DAILY_SPEND_SQL: &str = r#"SELECT entry."date", entry."tool_name", entry."spend"::numeric::text, entry."request_count" FROM "LiteLLM_DailyToolSpend" AS entry WHERE entry."date" >= $1 AND entry."date" <= $2 AND entry."tool_name" = ANY($3) ORDER BY entry."date" ASC, entry."spend" DESC, entry."tool_name""#;
const INDEX_TOTAL_SQL: &str = r#"SELECT COUNT(*)::bigint FROM "LiteLLM_SpendLogToolIndex" AS entry WHERE entry."tool_name" = $1 AND ($2::timestamp IS NULL OR entry."start_time" >= $2) AND ($3::timestamp IS NULL OR entry."start_time" <= $3)"#;
const INDEX_PAGE_SQL: &str = r#"SELECT entry."request_id", entry."start_time" FROM "LiteLLM_SpendLogToolIndex" AS entry WHERE entry."tool_name" = $1 AND ($2::timestamp IS NULL OR entry."start_time" >= $2) AND ($3::timestamp IS NULL OR entry."start_time" <= $3) ORDER BY entry."start_time" DESC, entry."request_id" DESC OFFSET $4 LIMIT $5"#;
const SPEND_LOGS_SQL: &str = r#"SELECT entry."request_id", entry."startTime", entry."model", entry."spend"::numeric::text, entry."total_tokens", entry."messages"::text, entry."proxy_server_request"::text FROM "LiteLLM_SpendLogs" AS entry WHERE entry."request_id" = ANY($1)"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendSumRow {
    pub tool_name: String,
    pub spend: Decimal,
    pub total_tokens: i64,
    pub request_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailySpendRow {
    pub date: String,
    pub tool_name: String,
    pub spend: Decimal,
    pub request_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRow {
    pub request_id: String,
    pub start_time: NaiveDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendLogRow {
    pub request_id: String,
    pub start_time: NaiveDateTime,
    pub model: String,
    pub spend: Decimal,
    pub total_tokens: i32,
    pub messages: Option<JsonData>,
    pub proxy_server_request: Option<JsonData>,
}

// Postgres renders a float8 as its shortest decimal form; a whole value needs the scale a JSON float carries.
#[must_use]
pub fn decimal_money(text: &str) -> Option<Decimal> {
    let value = text.parse::<Decimal>().ok()?;
    if value.scale() == 0 {
        return Some(value.rescale(1));
    }
    Some(value)
}

pub(crate) async fn top_tools(
    client: &Client,
    window: &SpendWindow,
) -> Result<Vec<SpendSumRow>, ToolReportError> {
    let params: [&(dyn ToSql + Sync); 3] = [&window.start_date, &window.end_date, &TOP_TOOL_LIMIT];
    let rows = client
        .query(TOP_TOOLS_SQL, &params)
        .await
        .map_err(ToolReportError::Query)?;
    rows.iter().map(spend_sum_row).collect()
}

pub(crate) async fn daily_spend(
    client: &Client,
    window: &SpendWindow,
    tool_names: &[String],
) -> Result<Vec<DailySpendRow>, ToolReportError> {
    let params: [&(dyn ToSql + Sync); 3] = [&window.start_date, &window.end_date, &tool_names];
    let rows = client
        .query(DAILY_SPEND_SQL, &params)
        .await
        .map_err(ToolReportError::Query)?;
    rows.iter().map(daily_spend_row).collect()
}

// Both log filters take the parsed day, so an unparsable bound drops out of the where clause.
pub(crate) async fn index_total(
    client: &Client,
    tool_name: &str,
    start: Option<NaiveDateTime>,
    end: Option<NaiveDateTime>,
) -> Result<i64, ToolReportError> {
    let params: [&(dyn ToSql + Sync); 3] = [&tool_name, &start, &end];
    let row = client
        .query_one(INDEX_TOTAL_SQL, &params)
        .await
        .map_err(ToolReportError::Query)?;
    row.try_get(0).map_err(ToolReportError::Query)
}

pub(crate) async fn index_page(
    client: &Client,
    tool_name: &str,
    start: Option<NaiveDateTime>,
    end: Option<NaiveDateTime>,
    offset: i64,
    limit: i64,
) -> Result<Vec<IndexRow>, ToolReportError> {
    let params: [&(dyn ToSql + Sync); 5] = [&tool_name, &start, &end, &offset, &limit];
    let rows = client
        .query(INDEX_PAGE_SQL, &params)
        .await
        .map_err(ToolReportError::Query)?;
    rows.iter().map(index_row).collect()
}

pub(crate) async fn spend_logs(
    client: &Client,
    request_ids: &[String],
) -> Result<Vec<SpendLogRow>, ToolReportError> {
    let params: [&(dyn ToSql + Sync); 1] = [&request_ids];
    let rows = client
        .query(SPEND_LOGS_SQL, &params)
        .await
        .map_err(ToolReportError::Query)?;
    rows.iter().map(spend_log_row).collect()
}

fn spend_sum_row(row: &Row) -> Result<SpendSumRow, ToolReportError> {
    let tool_name: String = row.try_get(0).map_err(ToolReportError::Query)?;
    let spend: String = row.try_get(1).map_err(ToolReportError::Query)?;
    let total_tokens: i64 = row.try_get(2).map_err(ToolReportError::Query)?;
    let request_count: i64 = row.try_get(3).map_err(ToolReportError::Query)?;
    Ok(SpendSumRow {
        tool_name,
        spend: money(&spend)?,
        total_tokens,
        request_count,
    })
}

fn daily_spend_row(row: &Row) -> Result<DailySpendRow, ToolReportError> {
    let date: String = row.try_get(0).map_err(ToolReportError::Query)?;
    let tool_name: String = row.try_get(1).map_err(ToolReportError::Query)?;
    let spend: String = row.try_get(2).map_err(ToolReportError::Query)?;
    let request_count: i64 = row.try_get(3).map_err(ToolReportError::Query)?;
    Ok(DailySpendRow {
        date,
        tool_name,
        spend: money(&spend)?,
        request_count,
    })
}

fn index_row(row: &Row) -> Result<IndexRow, ToolReportError> {
    let request_id: String = row.try_get(0).map_err(ToolReportError::Query)?;
    let start_time: NaiveDateTime = row.try_get(1).map_err(ToolReportError::Query)?;
    Ok(IndexRow {
        request_id,
        start_time,
    })
}

fn spend_log_row(row: &Row) -> Result<SpendLogRow, ToolReportError> {
    let request_id: String = row.try_get(0).map_err(ToolReportError::Query)?;
    let start_time: NaiveDateTime = row.try_get(1).map_err(ToolReportError::Query)?;
    let model: String = row.try_get(2).map_err(ToolReportError::Query)?;
    let spend: String = row.try_get(3).map_err(ToolReportError::Query)?;
    let total_tokens: i32 = row.try_get(4).map_err(ToolReportError::Query)?;
    let messages: Option<String> = row.try_get(5).map_err(ToolReportError::Query)?;
    let proxy_server_request: Option<String> = row.try_get(6).map_err(ToolReportError::Query)?;
    Ok(SpendLogRow {
        request_id,
        start_time,
        model,
        spend: money(&spend)?,
        total_tokens,
        messages: messages
            .as_deref()
            .and_then(|text| decode_stored_snippet(text.as_bytes())),
        proxy_server_request: proxy_server_request
            .as_deref()
            .and_then(|text| decode_stored_snippet(text.as_bytes())),
    })
}

// A stored JSONB value is always a JSON document, but nothing here may panic on one that is not.
fn money(text: &str) -> Result<Decimal, ToolReportError> {
    decimal_money(text).ok_or_else(|| ToolReportError::Failed {
        detail: format!("the stored spend value {text} is not a decimal number"),
    })
}
