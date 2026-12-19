mod logs;

use std::cmp::Ordering;
use std::fmt::Display;

use axum::body::to_bytes;
use axum::response::IntoResponse as _;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use betterlite_server_ops::tool_reports::days::spend_window;
use betterlite_server_ops::tool_reports::error::ToolReportError;
use betterlite_server_ops::tool_reports::rows::{
    DailySpendRow, SpendSumRow, TOP_TOOL_LIMIT, decimal_money,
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

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input.operation.as_str() {
            "spend" => scenarios(&input.scenarios, spend_answer),
            "logs" => scenarios(&input.scenarios, logs::logs_answer),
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
            spend: decimal_money(&seed.spend.to_string())
                .ok_or_else(|| failure(format!("not a money value: {}", seed.spend)))?,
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
            spend: decimal_money(&seed.spend.to_string())
                .ok_or_else(|| failure(format!("not a money value: {}", seed.spend)))?,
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
