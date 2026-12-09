use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::tool_records::records::{ToolUsageLogEntry, ToolUsageLogsResponse};
use betterlite_server_management::key_patch_fields::metadata::isoformat_timestamp;
use betterlite_server_management::list_api::plan::query::{DecodedQuery, decode_list_query};
use betterlite_server_management::team_lists::params::pydantic_integer;
use betterlite_server_management::user_activity::query::{QueryIssue, QueryIssues};

use crate::tool_reports::error::ToolReportError;
use crate::tool_reports::rows::{IndexRow, SpendLogRow};
use crate::tool_reports::snippet::input_snippet_for_tool_log;

const BOUND_MINIMUM: i64 = 1;
const PAGE_DEFAULT: i64 = 1;
const PAGE_SIZE_DEFAULT: i64 = 50;
const PAGE_SIZE_MAX: i64 = 100;
const INT_MESSAGE: &str = "Input should be a valid integer, unable to parse string as an integer";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogPagination {
    pub page: i64,
    pub page_size: i64,
}

// FastAPI validates the two query bounds in signature order and reports every failure in one 422.
pub fn log_pagination(raw_query: &[u8]) -> Result<LogPagination, ToolReportError> {
    let query = decode_list_query(raw_query);
    let mut issues: Vec<QueryIssue> = Vec::new();
    let page = bounded_integer(&query, "page", PAGE_DEFAULT, None, &mut issues);
    let page_size = bounded_integer(
        &query,
        "page_size",
        PAGE_SIZE_DEFAULT,
        Some(PAGE_SIZE_MAX),
        &mut issues,
    );
    if !issues.is_empty() {
        return Err(ToolReportError::Validation {
            issues: QueryIssues(issues),
        });
    }
    Ok(LogPagination { page, page_size })
}

#[must_use]
pub fn logs_response(
    index_rows: &[IndexRow],
    spend_logs: &[SpendLogRow],
    total: i64,
    pagination: LogPagination,
) -> ToolUsageLogsResponse {
    let mut log_by_id: BTreeMap<&str, &SpendLogRow> = BTreeMap::new();
    for row in spend_logs {
        log_by_id.insert(row.request_id.as_str(), row);
    }
    let mut logs: Vec<ToolUsageLogEntry> = Vec::with_capacity(index_rows.len());
    for index in index_rows {
        // LiteLLM skips an index row whose spend log is gone; the total still counted it.
        let Some(row) = log_by_id.get(index.request_id.as_str()) else {
            continue;
        };
        logs.push(ToolUsageLogEntry {
            id: row.request_id.clone(),
            timestamp: isoformat_timestamp(&Timestamp::Aware(
                row.start_time.and_utc().fixed_offset(),
            )),
            model: model_name(&row.model),
            spend: Some(row.spend),
            total_tokens: Some(i64::from(row.total_tokens)),
            input_snippet: input_snippet_for_tool_log(
                row.messages.as_ref(),
                row.proxy_server_request.as_ref(),
            ),
        });
    }
    ToolUsageLogsResponse {
        logs,
        total,
        page: pagination.page,
        page_size: pagination.page_size,
    }
}

fn bounded_integer(
    query: &DecodedQuery,
    name: &'static str,
    default: i64,
    maximum: Option<i64>,
    issues: &mut Vec<QueryIssue>,
) -> i64 {
    let Some(text) = query.last_value.get(name) else {
        return default;
    };
    let Some(value) = pydantic_integer(text) else {
        issues.push(QueryIssue {
            kind: "int_parsing",
            loc: ["query", name],
            msg: String::from(INT_MESSAGE),
        });
        return default;
    };
    if value < BOUND_MINIMUM {
        issues.push(QueryIssue {
            kind: "greater_than_equal",
            loc: ["query", name],
            msg: String::from("Input should be greater than or equal to 1"),
        });
    }
    if let Some(limit) = maximum
        && value > limit
    {
        issues.push(QueryIssue {
            kind: "less_than_equal",
            loc: ["query", name],
            msg: format!("Input should be less than or equal to {limit}"),
        });
    }
    value
}

// LiteLLM writes `getattr(sl, "model", None) or None`, so the empty default reads as absent.
fn model_name(model: &str) -> Option<String> {
    if model.is_empty() {
        return None;
    }
    Some(model.to_owned())
}
