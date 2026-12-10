use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::list_api::plan::query::decode_list_query;
use betterlite_server_ops::tool_reports::days::log_bounds;
use betterlite_server_ops::tool_reports::logs::{LogPagination, log_pagination, logs_response};
use betterlite_server_ops::tool_reports::rows::{IndexRow, SpendLogRow, decimal_money};
use chrono::NaiveDateTime;
use serde::Deserialize;
use serde_json::{Value, json};

use super::OK_STATUS;
use super::error_answer;
use super::failure;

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

pub(super) fn logs_answer(raw: &Value) -> HelperResult {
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
        spend: decimal_money(&seed.spend.to_string())
            .ok_or_else(|| failure(format!("not a money value: {}", seed.spend)))?,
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
