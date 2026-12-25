use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

// one ErrorLogs 429 group: a deployment, a UTC day and the count of exceptions
#[derive(Clone, Debug)]
pub struct DeploymentExceptionRow {
    pub api_base: String,
    pub date: NaiveDate,
    pub num_rate_limit_exceptions: i64,
}

// the same group without the deployment, which the ungrouped chart selects
#[derive(Clone, Debug)]
pub struct ExceptionRow {
    pub date: NaiveDate,
    pub num_rate_limit_exceptions: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DeploymentExceptionChart {
    pub api_base: String,
    pub daily_data: Vec<DeploymentExceptionDay>,
    pub sum_num_rate_limit_exceptions: i64,
}

// the raw row keeps its api_base inside the group's daily_data
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DeploymentExceptionDay {
    pub api_base: String,
    pub date: String,
    pub num_rate_limit_exceptions: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExceptionChart {
    pub daily_data: Vec<ExceptionDay>,
    pub sum_num_rate_limit_exceptions: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExceptionDay {
    pub date: String,
    pub num_rate_limit_exceptions: i64,
}

// one end_user group of LiteLLM_SpendLogs; SUM(spend) is cast to text so the sum stays a Decimal
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EndUserSpendRow {
    pub end_user: Option<String>,
    pub total_count: i64,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    pub total_spend: Option<Decimal>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EndUsersBody {
    pub end_users: Vec<Option<String>>,
}
