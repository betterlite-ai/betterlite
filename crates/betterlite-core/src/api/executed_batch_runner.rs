#![expect(
    clippy::multiple_inherent_impl,
    clippy::disallowed_types,
    reason = "domain modules stay within the 300-line limit, and the upstream batch record requires its opaque provider_fields passthrough map"
)]

mod create;
pub mod error;
pub mod execute;
pub mod ports;
pub mod records;
mod row_execution;
pub mod rows;
pub mod runner;
mod tests;

use std::time::Duration;

use betterlite_config::sections::executed_batch_runner::Settings as ConfigSettings;
use betterlite_openai::api::batch_records::LiteLLMBatchCreateRequest;
use betterlite_openai::batches::records::BatchObject;
use serde::Deserialize;

use crate::api::executed_batch_input::BatchInputLine;
use crate::api::executed_batch_input::parse::BatchEndpoint;
use crate::api::request_principal_metadata::PrincipalFacts;

// _CANCEL_POLL_SECONDS: the stop watch reloads the batch status at most once a second
pub const CANCEL_POLL_SECONDS: f64 = 1.0;
// _HEARTBEAT_SECONDS: each running batch touches its row every 30 seconds
pub const HEARTBEAT_SECONDS: u64 = 30;
// LITELLM_EXECUTED_BATCH_CONCURRENCY defaults to 4 and the config never resolves it below 1
pub const DEFAULT_CONCURRENCY: usize = 4;
pub const COMPLETION_WINDOW_SECONDS: u32 = 24 * 60 * 60;
pub const RUNNER_LOST_MESSAGE: &str =
    "the proxy replica running this batch stopped before it finished; resubmit the batch";
pub const UPLOAD_GUIDANCE: &str = concat!(
    "upload it through POST /v1/files with purpose=batch and either the x-litellm-model header or ",
    "the target_model_names form field naming the model, so LiteLLM keeps the file and runs the ",
    "batch itself"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutedBatchRunnerSettings {
    pub concurrency: usize,
    pub heartbeat: Duration,
    pub completion_window_seconds: u32,
}

impl Default for ExecutedBatchRunnerSettings {
    fn default() -> Self {
        Self {
            concurrency: DEFAULT_CONCURRENCY,
            heartbeat: Duration::from_secs(HEARTBEAT_SECONDS),
            completion_window_seconds: COMPLETION_WINDOW_SECONDS,
        }
    }
}

// the loaded config gives the concurrency; the heartbeat and the completion window stay LiteLLM's constants
impl From<ConfigSettings> for ExecutedBatchRunnerSettings {
    fn from(settings: ConfigSettings) -> Self {
        Self {
            concurrency: settings.concurrency,
            heartbeat: Duration::from_secs(HEARTBEAT_SECONDS),
            completion_window_seconds: COMPLETION_WINDOW_SECONDS,
        }
    }
}

// The request's endpoint is the proxy's full batch endpoint, and only the four executed routes pass validation
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateExecutedBatch {
    pub request: LiteLLMBatchCreateRequest,
    pub input_file_id: String,
    pub model: String,
    pub provider: String,
    #[serde(default)]
    pub principal: PrincipalFacts,
    #[serde(default)]
    pub request_tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelExecutedBatch {
    pub batch_id: String,
    #[serde(default)]
    pub principal: PrincipalFacts,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailAbandonedExecutedBatch {
    pub batch: BatchObject,
    #[serde(default)]
    pub principal: PrincipalFacts,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutedBatchRunnerInput {
    Create(CreateExecutedBatch),
    Cancel(CancelExecutedBatch),
    FailAbandoned(FailAbandonedExecutedBatch),
}

#[derive(Debug, Clone)]
pub struct CreatedBatch {
    pub batch: BatchObject,
    pub run: BatchRun,
}

#[derive(Debug, Clone)]
pub struct BatchRun {
    pub unified_batch_id: String,
    pub llm_batch_id: String,
    pub model: String,
    pub endpoint: BatchEndpoint,
    pub lines: Vec<BatchInputLine>,
    pub principal: PrincipalFacts,
    pub request_tags: Vec<String>,
    pub deadline: f64,
}

#[derive(Debug, Clone)]
pub enum ExecutedBatchRunnerResult {
    Created(Box<CreatedBatch>),
    Cancelled(BatchObject),
    Failed(BatchObject),
}
