use std::sync::Arc;

use axum::Json;
use axum::extract::Extension;
use chrono::{DateTime, Utc};

use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_records::records::{
    LiteLLMToolTableRow, ToolDetailResponse, ToolInputPolicy, ToolListResponse, ToolPolicyOption,
    ToolPolicyOptionsResponse, ToolSpendResponse, ToolUsageLogsResponse,
};
use betterlite_db::tool_records::{overrides, queries};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_management::list_api::plan::query::decode_list_query;
use betterlite_server_management::user_activity::query::{QueryIssue, QueryIssues};

use crate::tool_reports::days::{log_bounds, spend_window};
use crate::tool_reports::error::ToolReportError;
use crate::tool_reports::logs::{LogPagination, log_pagination, logs_response};
use crate::tool_reports::rows::{IndexPageQuery, index_page, spend_logs, spend_rows};
use crate::tool_reports::spend::{require_spend_role, spend_response};

const INPUT_POLICY_ISSUE: &str = "Input should be 'trusted', 'untrusted' or 'blocked'";

#[must_use]
pub fn policy_options() -> ToolPolicyOptionsResponse {
    ToolPolicyOptionsResponse {
        input_policies: vec![
            policy_option(
                "untrusted",
                "Untrusted",
                "Tool accepts any input, including data from untrusted tool outputs. Default for newly discovered tools.",
            ),
            policy_option(
                "trusted",
                "Trusted",
                "Tool requires trusted input. Blocked if the conversation contains output from any tool with output_policy=untrusted.",
            ),
            policy_option(
                "blocked",
                "Blocked",
                "Tool is completely prohibited. Any attempt to call it is rejected.",
            ),
        ],
        output_policies: vec![
            policy_option(
                "untrusted",
                "Untrusted",
                "Tool output may contain unsafe content (prompt injection, risky code). Downstream tools with input_policy=trusted will be blocked.",
            ),
            policy_option(
                "trusted",
                "Trusted",
                "Tool output is verified safe. Will not trigger trust-chain blocks on downstream tools.",
            ),
        ],
    }
}

fn policy_option(value: &str, label: &str, description: &str) -> ToolPolicyOption {
    ToolPolicyOption {
        value: String::from(value),
        label: String::from(label),
        description: String::from(description),
    }
}

pub async fn list_tools_report(
    store: Option<&Arc<PostgresStore>>,
    raw_query: &[u8],
) -> Result<Json<ToolListResponse>, ToolReportError> {
    let filter = input_policy_filter(raw_query)?;
    let database = store.ok_or(ToolReportError::NoDatabase)?;
    let client = database.session().await?;
    let tools = queries::list_tools(Some(&client), filter).await;
    let total = i64::try_from(tools.len()).map_err(|_error| ToolReportError::Failed {
        detail: String::from("the tool list is longer than the response can count"),
    })?;
    Ok(Json(ToolListResponse { tools, total }))
}

pub async fn tool_spend(
    store: Option<&Arc<PostgresStore>>,
    caller: Option<&Extension<AuthContext>>,
    raw_query: &[u8],
    now: DateTime<Utc>,
) -> Result<Json<ToolSpendResponse>, ToolReportError> {
    require_spend_role(caller_role(caller)?.as_deref())?;
    let database = store.ok_or(ToolReportError::NoDatabase)?;
    let window = spend_window(raw_query, now)?;
    let client = database.session().await?;
    let (by_tool_rows, daily_rows) = spend_rows(&client, &window).await?;
    Ok(Json(spend_response(&by_tool_rows, &daily_rows, &window)))
}

pub async fn tool_detail(
    store: Option<&Arc<PostgresStore>>,
    tool_name: &str,
) -> Result<Json<ToolDetailResponse>, ToolReportError> {
    let database = store.ok_or(ToolReportError::NoDatabase)?;
    let client = database.session().await?;
    let tool = tool_or_not_found(queries::get_tool(Some(&client), tool_name).await, tool_name)?;
    let tool_overrides = overrides::list_overrides_for_tool(Some(&client), tool_name).await;
    let detail = ToolDetailResponse {
        tool,
        overrides: tool_overrides,
    };
    Ok(Json(detail))
}

pub async fn tool_usage_logs(
    store: Option<&Arc<PostgresStore>>,
    tool_name: &str,
    raw_query: &[u8],
) -> Result<Json<ToolUsageLogsResponse>, ToolReportError> {
    let pagination = log_pagination(raw_query)?;
    let query = decode_list_query(raw_query);
    let (start, end) = log_bounds(
        query.last_value.get("start_date").map(String::as_str),
        query.last_value.get("end_date").map(String::as_str),
    );
    let database = store.ok_or(ToolReportError::NoDatabase)?;
    let client = database.session().await?;
    let offset = page_offset(pagination)?;
    let page_query = IndexPageQuery {
        start,
        end,
        offset,
        limit: pagination.page_size,
    };
    let (total, index_rows) = index_page(&client, tool_name, &page_query).await?;
    let request_ids: Vec<String> = index_rows
        .iter()
        .map(|row| row.request_id.clone())
        .collect();
    let log_rows = if request_ids.is_empty() {
        Vec::new()
    } else {
        spend_logs(&client, &request_ids).await?
    };
    Ok(Json(logs_response(
        &index_rows,
        &log_rows,
        total,
        pagination,
    )))
}

pub async fn tool_by_name(
    store: Option<&Arc<PostgresStore>>,
    tool_name: &str,
) -> Result<Json<LiteLLMToolTableRow>, ToolReportError> {
    let tool = fetch_tool(store, tool_name).await?;
    Ok(Json(tool))
}

async fn fetch_tool(
    store: Option<&Arc<PostgresStore>>,
    tool_name: &str,
) -> Result<LiteLLMToolTableRow, ToolReportError> {
    let database = store.ok_or(ToolReportError::NoDatabase)?;
    let client = database.session().await?;
    tool_or_not_found(queries::get_tool(Some(&client), tool_name).await, tool_name)
}

fn tool_or_not_found(
    tool: Option<LiteLLMToolTableRow>,
    tool_name: &str,
) -> Result<LiteLLMToolTableRow, ToolReportError> {
    tool.ok_or_else(|| ToolReportError::ToolNotFound {
        tool_name: tool_name.to_owned(),
    })
}

fn page_offset(pagination: LogPagination) -> Result<i64, ToolReportError> {
    pagination
        .page
        .checked_sub(1)
        .and_then(|pages| pages.checked_mul(pagination.page_size))
        .ok_or_else(|| ToolReportError::Failed {
            detail: String::from("the page offset is too large to compute"),
        })
}

// The list filter accepts exactly LiteLLM's three literals, and a repeated parameter keeps its last value.
pub fn input_policy_filter(raw_query: &[u8]) -> Result<Option<ToolInputPolicy>, ToolReportError> {
    let query = decode_list_query(raw_query);
    let Some(value) = query.last_value.get("input_policy") else {
        return Ok(None);
    };
    match value.as_str() {
        "trusted" => Ok(Some(ToolInputPolicy::Trusted)),
        "untrusted" => Ok(Some(ToolInputPolicy::Untrusted)),
        "blocked" => Ok(Some(ToolInputPolicy::Blocked)),
        _ => Err(ToolReportError::Validation {
            issues: QueryIssues(vec![QueryIssue {
                kind: "literal_error",
                loc: ["query", "input_policy"],
                msg: String::from(INPUT_POLICY_ISSUE),
            }]),
        }),
    }
}

fn caller_role(caller: Option<&Extension<AuthContext>>) -> Result<Option<String>, ToolReportError> {
    let Some(Extension(context)) = caller else {
        return Ok(None);
    };
    let identity =
        caller_identity(&context.principal).map_err(|_error| ToolReportError::Failed {
            detail: String::from("the caller role could not be read"),
        })?;
    Ok(identity.user_role)
}
