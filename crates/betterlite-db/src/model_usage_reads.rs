pub mod postgres;
mod tests;

use std::future::Future;
use std::pin::Pin;

use rust_decimal::Decimal;

use crate::postgres_store::errors::DbError;

// The six LiteLLM_DailyModelUsage columns every grouped read sums; an empty group sums to 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageSums {
    pub spend: Decimal,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub request_count: i64,
    pub successful_requests: i64,
    pub failed_requests: i64,
}

// The model_group, model and custom_llm_provider triple, so two providers behind one group stay apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deployment {
    pub model_group: String,
    pub model: String,
    pub custom_llm_provider: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentUsage {
    pub deployment: Deployment,
    pub sums: UsageSums,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyDeploymentUsage {
    pub date: String,
    pub usage: DeploymentUsage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateUsage {
    pub date: String,
    pub sums: UsageSums,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskUsage {
    pub task_type: String,
    pub usage: DeploymentUsage,
}

// The stored ISO date text bounds the window on both ends: date >= start and date <= end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageWindow {
    pub start: String,
    pub end: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ModelUsageReadError {
    #[error("the model usage read failed")]
    Database(#[from] DbError),
    #[error("a model usage spend sum is not a finite number")]
    NonFiniteSpend,
}

pub type UsageReadFuture<'reads, Rows> =
    Pin<Box<dyn Future<Output = Result<Rows, ModelUsageReadError>> + Send + 'reads>>;

// The four group_by calls of model_insights_endpoints.py; each read has a fixed order, so a stable ranking breaks ties the same way every time.
pub trait ModelUsageReads: Send + Sync {
    fn by_deployment<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
    ) -> UsageReadFuture<'reads, Vec<DeploymentUsage>>;

    fn daily_by_deployment<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
        deployments: &'reads [Deployment],
    ) -> UsageReadFuture<'reads, Vec<DailyDeploymentUsage>>;

    fn by_date<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
    ) -> UsageReadFuture<'reads, Vec<DateUsage>>;

    fn by_task<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
    ) -> UsageReadFuture<'reads, Vec<TaskUsage>>;
}
