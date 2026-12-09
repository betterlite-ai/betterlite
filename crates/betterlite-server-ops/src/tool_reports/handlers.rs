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
use crate::tool_reports::logs::{log_pagination, logs_response};
use crate::tool_reports::rows::{daily_spend, index_page, index_total, spend_logs, top_tools};
use crate::tool_reports::spend::{spend_allowed, spend_response};

const INPUT_POLICY_ISSUE: &str = "Input should be 'trusted', 'untrusted' or 'blocked'";

#[must_use]
pub fn policy_options() -> ToolPolicyOptionsResponse {
    ToolPolicyOptionsResponse {
        input_policies: vec![
            ToolPolicyOption {
                value: String::from("untrusted"),
                label: String::from("Untrusted"),
                description: String::from(
                    "Tool accepts any input, including data from untrusted tool outputs. Default for newly discovered tools.",
                ),
            },
            ToolPolicyOption {
                value: String::from("trusted"),
                label: String::from("Trusted"),
                description: String::from(
                    "Tool requires trusted input. Blocked if the conversation contains output from any tool with output_policy=untrusted.",
                ),
            },
            ToolPolicyOption {
                value: String::from("blocked"),
                label: String::from("Blocked"),
                description: String::from(
                    "Tool is completely prohibited. Any attempt to call it is rejected.",
                ),
            },
        ],
        output_policies: vec![
            ToolPolicyOption {
                value: String::from("untrusted"),
                label: String::from("Untrusted"),
                description: String::from(
                    "Tool output may contain unsafe content (prompt injection, risky code). Downstream tools with input_policy=trusted will be blocked.",
                ),
            },
            ToolPolicyOption {
                value: String::from("trusted"),
                label: String::from("Trusted"),
                description: String::from(
                    "Tool output is verified safe. Will not trigger trust-chain blocks on downstream tools.",
                ),
            },
        ],
    }
}

pub async fn list_tools_report(
    store: Option<&Arc<PostgresStore>>,
    raw_query: &[u8],
) -> Result<Json<ToolListResponse>, ToolReportError> {
    let filter = input_policy_filter(raw_query)?;
    let database = store.ok_or(ToolReportError::NoDatabase)?;
    let client = database.session().await?;
    let tools = queries::list_tools(Some(&*client), filter).await;
    let total = i64::try_from(tools.len()).map_err(|_| ToolReportError::Failed {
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
    let role = caller_role(caller)?;
    if !spend_allowed(role.as_deref()) {
        return Err(ToolReportError::SpendForbidden);
    }
    let database = store.ok_or(ToolReportError::NoDatabase)?;
    let window = spend_window(raw_query, now)?;
    let client = database.session().await?;
    let by_tool_rows = top_tools(&client, &window).await?;
    let names: Vec<String> = by_tool_rows
        .iter()
        .map(|row| row.tool_name.clone())
        .collect();
    let daily_rows = if names.is_empty() {
        Vec::new()
    } else {
        daily_spend(&client, &window, &names).await?
    };
    Ok(Json(spend_response(&by_tool_rows, &daily_rows, &window)))
}

pub async fn tool_detail(
    store: Option<&Arc<PostgresStore>>,
    tool_name: &str,
) -> Result<Json<ToolDetailResponse>, ToolReportError> {
    let database = store.ok_or(ToolReportError::NoDatabase)?;
    let client = database.session().await?;
    let Some(tool) = queries::get_tool(Some(&*client), tool_name).await else {
        return Err(ToolReportError::ToolNotFound {
            tool_name: tool_name.to_owned(),
        });
    };
    let tool_overrides = overrides::list_overrides_for_tool(Some(&*client), tool_name).await;
    Ok(Json(ToolDetailResponse {
        tool,
        overrides: tool_overrides,
    }))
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
    let total = index_total(&client, tool_name, start, end).await?;
    let offset = (pagination.page - 1)
        .checked_mul(pagination.page_size)
        .ok_or_else(|| ToolReportError::Failed {
            detail: String::from("the page offset is too large to compute"),
        })?;
    let index_rows =
        index_page(&client, tool_name, start, end, offset, pagination.page_size).await?;
    let request_ids: Vec<String> = index_rows
        .iter()
        .map(|row| row.request_id.clone())
        .collect();
    let spend_rows = if request_ids.is_empty() {
        Vec::new()
    } else {
        spend_logs(&client, &request_ids).await?
    };
    Ok(Json(logs_response(
        &index_rows,
        &spend_rows,
        total,
        pagination,
    )))
}

pub async fn tool_by_name(
    store: Option<&Arc<PostgresStore>>,
    tool_name: &str,
) -> Result<Json<LiteLLMToolTableRow>, ToolReportError> {
    let database = store.ok_or(ToolReportError::NoDatabase)?;
    let client = database.session().await?;
    let Some(tool) = queries::get_tool(Some(&*client), tool_name).await else {
        return Err(ToolReportError::ToolNotFound {
            tool_name: tool_name.to_owned(),
        });
    };
    Ok(Json(tool))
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
    let identity = caller_identity(&context.principal).map_err(|_| ToolReportError::Failed {
        detail: String::from("the caller role could not be read"),
    })?;
    Ok(identity.user_role)
}
