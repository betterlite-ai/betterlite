use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use tokio_postgres::Client;
use tokio_postgres::types::ToSql;

use betterlite_db::budget_permission_rows::JsonData;

use crate::tool_reports::days::SpendWindow;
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
    let mut value = text.parse::<Decimal>().ok()?;
    if value.scale() == 0 {
        value.rescale(1);
    }
    Some(value)
}

// The top spenders and their daily rows come from one call, and only the top names get a daily query.
pub(crate) async fn spend_rows(
    client: &Client,
    window: &SpendWindow,
) -> Result<(Vec<SpendSumRow>, Vec<DailySpendRow>), ToolReportError> {
    let params: [&(dyn ToSql + Sync); 3] = [&window.start_date, &window.end_date, &TOP_TOOL_LIMIT];
    let top_rows = client.query(TOP_TOOLS_SQL, &params).await?;
    let mut by_tool: Vec<SpendSumRow> = Vec::with_capacity(top_rows.len());
    for row in &top_rows {
        let name: String = row.try_get(0)?;
        let spend: String = row.try_get(1)?;
        let total_tokens: i64 = row.try_get(2)?;
        let request_count: i64 = row.try_get(3)?;
        by_tool.push(SpendSumRow {
            tool_name: name,
            spend: money(&spend)?,
            total_tokens,
            request_count,
        });
    }
    let names: Vec<String> = by_tool.iter().map(|top| top.tool_name.clone()).collect();
    if names.is_empty() {
        return Ok((by_tool, Vec::new()));
    }
    let name_slice: &[String] = &names;
    let day_params: [&(dyn ToSql + Sync); 3] = [&window.start_date, &window.end_date, &name_slice];
    let day_rows = client.query(DAILY_SPEND_SQL, &day_params).await?;
    let mut daily: Vec<DailySpendRow> = Vec::with_capacity(day_rows.len());
    for row in &day_rows {
        let date: String = row.try_get(0)?;
        let day_name: String = row.try_get(1)?;
        let spend: String = row.try_get(2)?;
        let request_count: i64 = row.try_get(3)?;
        daily.push(DailySpendRow {
            date,
            tool_name: day_name,
            spend: money(&spend)?,
            request_count,
        });
    }
    Ok((by_tool, daily))
}

#[derive(Debug, Clone)]
pub struct IndexPageQuery {
    pub start: Option<NaiveDateTime>,
    pub end: Option<NaiveDateTime>,
    pub offset: i64,
    pub limit: i64,
}

// An unparsable bound is dropped, and the total still counts a row whose spend log is gone.
pub(crate) async fn index_page(
    client: &Client,
    tool_name: &str,
    query: &IndexPageQuery,
) -> Result<(i64, Vec<IndexRow>), ToolReportError> {
    let params: [&(dyn ToSql + Sync); 3] = [&tool_name, &query.start, &query.end];
    let total: i64 = client
        .query_one(INDEX_TOTAL_SQL, &params)
        .await?
        .try_get(0)?;
    let page_params: [&(dyn ToSql + Sync); 5] = [
        &tool_name,
        &query.start,
        &query.end,
        &query.offset,
        &query.limit,
    ];
    let rows = client.query(INDEX_PAGE_SQL, &page_params).await?;
    let mut page: Vec<IndexRow> = Vec::with_capacity(rows.len());
    for row in &rows {
        let request_id: String = row.try_get(0)?;
        let start_time: NaiveDateTime = row.try_get(1)?;
        page.push(IndexRow {
            request_id,
            start_time,
        });
    }
    Ok((total, page))
}

pub(crate) async fn spend_logs(
    client: &Client,
    request_ids: &[String],
) -> Result<Vec<SpendLogRow>, ToolReportError> {
    let params: [&(dyn ToSql + Sync); 1] = [&request_ids];
    let rows = client.query(SPEND_LOGS_SQL, &params).await?;
    let mut logs: Vec<SpendLogRow> = Vec::with_capacity(rows.len());
    for row in &rows {
        let request_id: String = row.try_get(0)?;
        let start_time: NaiveDateTime = row.try_get(1)?;
        let model: String = row.try_get(2)?;
        let spend: String = row.try_get(3)?;
        let total_tokens: i32 = row.try_get(4)?;
        let messages: Option<String> = row.try_get(5)?;
        let request: Option<String> = row.try_get(6)?;
        // The columns come back as JSONB text, and a value that does not parse leaves the field empty.
        logs.push(SpendLogRow {
            request_id,
            start_time,
            model,
            spend: money(&spend)?,
            total_tokens,
            messages: messages
                .as_deref()
                .and_then(|text| serde_json::from_slice::<JsonData>(text.as_bytes()).ok()),
            proxy_server_request: request
                .as_deref()
                .and_then(|text| serde_json::from_slice::<JsonData>(text.as_bytes()).ok()),
        });
    }
    Ok(logs)
}

// A stored spend text that is not a decimal number answers 500 Failed rather than panicking.
fn money(text: &str) -> Result<Decimal, ToolReportError> {
    decimal_money(text).ok_or_else(|| ToolReportError::Failed {
        detail: format!("the stored spend value {text} is not a decimal number"),
    })
}
