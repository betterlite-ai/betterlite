use betterlite_db::tool_records::records::{
    ToolSpendDailyEntry, ToolSpendEntry, ToolSpendResponse,
};

use crate::config_fields::ports::{PROXY_ADMIN_ROLE, PROXY_ADMIN_VIEWER_ROLE};
use crate::tool_reports::days::SpendWindow;
use crate::tool_reports::error::ToolReportError;
use crate::tool_reports::rows::{DailySpendRow, SpendSumRow};

// LiteLLM's role tuple holds the admin and the read-only admin, and nothing else.
pub fn require_spend_role(role: Option<&str>) -> Result<(), ToolReportError> {
    if matches!(role, Some(PROXY_ADMIN_ROLE | PROXY_ADMIN_VIEWER_ROLE)) {
        Ok(())
    } else {
        Err(ToolReportError::SpendForbidden)
    }
}

#[must_use]
pub fn spend_response(
    by_tool_rows: &[SpendSumRow],
    daily_rows: &[DailySpendRow],
    window: &SpendWindow,
) -> ToolSpendResponse {
    let mut by_tool: Vec<ToolSpendEntry> = Vec::with_capacity(by_tool_rows.len());
    for row in by_tool_rows {
        by_tool.push(ToolSpendEntry {
            tool_name: row.tool_name.clone(),
            spend: row.spend,
            call_count: row.request_count,
            total_tokens: row.total_tokens,
        });
    }
    let mut daily: Vec<ToolSpendDailyEntry> = Vec::with_capacity(daily_rows.len());
    for row in daily_rows {
        daily.push(ToolSpendDailyEntry {
            date: row.date.clone(),
            tool_name: row.tool_name.clone(),
            spend: row.spend,
            call_count: row.request_count,
        });
    }
    ToolSpendResponse {
        by_tool,
        daily,
        start_date: Some(window.start_date.clone()),
        end_date: Some(window.end_date.clone()),
    }
}
