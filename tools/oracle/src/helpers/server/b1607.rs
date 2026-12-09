use std::cmp::Ordering;
use std::fmt::Display;

use axum::body::to_bytes;
use axum::response::IntoResponse as _;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::list_api::plan::query::decode_list_query;
use chrono::{DateTime, NaiveDateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use betterlite_server_ops::tool_reports::days::{log_bounds, spend_window};
use betterlite_server_ops::tool_reports::error::ToolReportError;
use betterlite_server_ops::tool_reports::logs::{LogPagination, log_pagination, logs_response};
use betterlite_server_ops::tool_reports::rows::{
    DailySpendRow, IndexRow, SpendLogRow, SpendSumRow, TOP_TOOL_LIMIT, decimal_money,
};
use betterlite_server_ops::tool_reports::spend::{require_spend_role, spend_response};

const OK_STATUS: u16 = 200;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Input {
    operation: String,
    #[serde(default)]
    scenarios: Vec<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct SpendScenario {
    #[serde(default)]
    role: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    by_tool: Vec<SpendSeed>,
    #[serde(default)]
    daily: Vec<DailySeed>,
}

#[derive(Debug, Clone, Deserialize)]
struct SpendSeed {
    tool_name: String,
    spend: Value,
    total_tokens: i64,
    request_count: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct DailySeed {
    date: String,
    tool_name: String,
    spend: Value,
    request_count: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct LogsScenario {
    tool_name: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    index_rows: Vec<IndexSeed>,
    #[serde(default)]
    spend_logs: Vec<LogSeed>,
}

#[derive(Debug, Clone, Deserialize)]
struct IndexSeed {
    request_id: String,
    tool_name: String,
    start_time: String,
}

#[derive(Debug, Clone, Deserialize)]
struct LogSeed {
    request_id: String,
    start_time: String,
    #[serde(default)]
    model: String,
    spend: Value,
    total_tokens: i32,
    #[serde(default)]
    messages: Option<Value>,
    #[serde(default)]
    proxy_server_request: Option<Value>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input.operation.as_str() {
            "spend" => scenarios(&input.scenarios, spend_answer),
            "logs" => scenarios(&input.scenarios, logs_answer),
            other => Err(failure(format!("unknown b1607 operation: {other}"))),
        }
    }
}

fn scenarios(scenarios: &[Value], answer_one: fn(&Value) -> HelperResult) -> HelperResult {
    let mut answers: Vec<Value> = Vec::with_capacity(scenarios.len());
    for scenario in scenarios {
        answers.push(answer_one(scenario)?);
    }
    Ok(Value::Array(answers))
}

fn spend_answer(raw: &Value) -> HelperResult {
    let scenario: SpendScenario = serde_json::from_value(raw.clone()).map_err(failure)?;
    if let Err(error) = require_spend_role(Some(scenario.role.as_str())) {
        return error_answer(error);
    }
    // Every spend case sends both bounds, so this sentinel never decides the window.
    let now: DateTime<Utc> = DateTime::UNIX_EPOCH;
    let window = match spend_window(scenario.query.as_bytes(), now) {
        Ok(window) => window,
        Err(error) => return error_answer(error),
    };
    let by_tool = top_spenders(&scenario.by_tool)?;
    let daily = daily_spenders(&scenario.daily, &by_tool)?;
    let body = serde_json::to_value(spend_response(&by_tool, &daily, &window)).map_err(failure)?;
    Ok(json!({"status": OK_STATUS, "body": body}))
}

fn top_spenders(seeds: &[SpendSeed]) -> Result<Vec<SpendSumRow>, Box<HelperError>> {
    let mut by_tool: Vec<SpendSumRow> = Vec::with_capacity(seeds.len());
    for seed in seeds {
        by_tool.push(SpendSumRow {
            tool_name: seed.tool_name.clone(),
            spend: money(&seed.spend)?,
            total_tokens: seed.total_tokens,
            request_count: seed.request_count,
        });
    }
    by_tool.sort_by(|left, right| {
        right
            .spend
            .cmp(&left.spend)
            .then_with(|| left.tool_name.cmp(&right.tool_name))
    });
    let limit = usize::try_from(TOP_TOOL_LIMIT).map_err(failure)?;
    by_tool.truncate(limit);
    Ok(by_tool)
}

fn daily_spenders(
    seeds: &[DailySeed],
    by_tool: &[SpendSumRow],
) -> Result<Vec<DailySpendRow>, Box<HelperError>> {
    let mut daily: Vec<DailySpendRow> = Vec::with_capacity(seeds.len());
    for seed in seeds {
        daily.push(DailySpendRow {
            date: seed.date.clone(),
            tool_name: seed.tool_name.clone(),
            spend: money(&seed.spend)?,
            request_count: seed.request_count,
        });
    }
    daily.retain(|row| by_tool.iter().any(|top| top.tool_name == row.tool_name));
    daily.sort_by(daily_order);
    Ok(daily)
}

// The SQL orders daily rows by date ascending, then spend descending, then the tool name.
fn daily_order(left: &DailySpendRow, right: &DailySpendRow) -> Ordering {
    left.date
        .cmp(&right.date)
        .then_with(|| right.spend.cmp(&left.spend))
        .then_with(|| left.tool_name.cmp(&right.tool_name))
}

fn logs_answer(raw: &Value) -> HelperResult {
    let scenario: LogsScenario = serde_json::from_value(raw.clone()).map_err(failure)?;
    let pagination = match log_pagination(scenario.query.as_bytes()) {
        Ok(pagination) => pagination,
        Err(error) => return error_answer(error),
    };
    let (total, page) = paged_rows(&scenario, pagination)?;
    let selected = selected_logs(&page, &scenario.spend_logs)?;
    let response = logs_response(&page, &selected, total, pagination);
    let body = serde_json::to_value(response).map_err(failure)?;
    Ok(json!({"status": OK_STATUS, "body": body}))
}

fn paged_rows(
    scenario: &LogsScenario,
    pagination: LogPagination,
) -> Result<(i64, Vec<IndexRow>), Box<HelperError>> {
    let rows = filtered_rows(scenario)?;
    let total = i64::try_from(rows.len()).map_err(failure)?;
    let offset = pagination
        .page
        .checked_sub(1)
        .and_then(|pages| pages.checked_mul(pagination.page_size))
        .ok_or_else(|| failure("the page offset is too large to compute"))?;
    let skip = usize::try_from(offset).map_err(failure)?;
    let size = usize::try_from(pagination.page_size).map_err(failure)?;
    let page: Vec<IndexRow> = rows.into_iter().skip(skip).take(size).collect();
    Ok((total, page))
}

fn filtered_rows(scenario: &LogsScenario) -> Result<Vec<IndexRow>, Box<HelperError>> {
    let query = decode_list_query(scenario.query.as_bytes());
    let (start, end) = log_bounds(
        query.last_value.get("start_date").map(String::as_str),
        query.last_value.get("end_date").map(String::as_str),
    );
    let mut rows: Vec<IndexRow> = Vec::with_capacity(scenario.index_rows.len());
    for seed in &scenario.index_rows {
        if seed.tool_name != scenario.tool_name {
            continue;
        }
        let logged_at = seed.start_time.parse::<NaiveDateTime>().map_err(failure)?;
        if start.is_some_and(|bound| logged_at < bound) {
            continue;
        }
        if end.is_some_and(|bound| logged_at > bound) {
            continue;
        }
        rows.push(IndexRow {
            request_id: seed.request_id.clone(),
            start_time: logged_at,
        });
    }
    rows.sort_by(|left, right| {
        right
            .start_time
            .cmp(&left.start_time)
            .then_with(|| right.request_id.cmp(&left.request_id))
    });
    Ok(rows)
}

fn selected_logs(
    page: &[IndexRow],
    seeds: &[LogSeed],
) -> Result<Vec<SpendLogRow>, Box<HelperError>> {
    let mut selected: Vec<SpendLogRow> = Vec::with_capacity(page.len());
    for index in page {
        let Some(log_seed) = seeds
            .iter()
            .find(|candidate| candidate.request_id == index.request_id)
        else {
            continue;
        };
        selected.push(spend_log(log_seed)?);
    }
    Ok(selected)
}

fn spend_log(seed: &LogSeed) -> Result<SpendLogRow, Box<HelperError>> {
    let start_time = seed.start_time.parse::<NaiveDateTime>().map_err(failure)?;
    Ok(SpendLogRow {
        request_id: seed.request_id.clone(),
        start_time,
        model: seed.model.clone(),
        spend: money(&seed.spend)?,
        total_tokens: seed.total_tokens,
        messages: data(seed.messages.as_ref())?,
        proxy_server_request: data(seed.proxy_server_request.as_ref())?,
    })
}

fn data(value: Option<&Value>) -> Result<Option<JsonData>, Box<HelperError>> {
    value
        .map(|json| serde_json::from_value(json.clone()).map_err(failure))
        .transpose()
}

fn money(value: &Value) -> Result<Decimal, Box<HelperError>> {
    decimal_money(&value.to_string()).ok_or_else(|| failure(format!("not a money value: {value}")))
}

fn error_answer(error: ToolReportError) -> HelperResult {
    let response = error.into_response();
    let status = response.status().as_u16();
    let bytes = runtime()?
        .block_on(to_bytes(response.into_body(), usize::MAX))
        .map_err(failure)?;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok(json!({"status": status, "body": body}))
}

fn runtime() -> Result<Runtime, Box<HelperError>> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(failure)
}

fn failure<Message>(message: Message) -> Box<HelperError>
where
    Message: Display,
{
    Box::new(HelperError {
        class: "RuntimeError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_string(),
    })
}
