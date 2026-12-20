use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::parse::BatchEndpoint;
use super::transition::BatchStatus;

// One call of the executed-batch slice: the preview and transitions the runner reads besides its own store
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutedBatchInputInput {
    pub call: ExecutedBatchInputCall,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutedBatchInputCall {
    Provider {
        credentials: JsonObject,
    },
    Upstream {
        credentials: JsonObject,
        provider: String,
    },
    ProviderFor {
        credentials: JsonObject,
    },
    ResolveProvider {
        model: String,
        #[serde(default)]
        team_id: Option<String>,
    },
    Decode {
        raw: String,
    },
    Parse {
        content: String,
        endpoint: BatchEndpoint,
        model: String,
        #[serde(default)]
        allow_client_side_credentials: bool,
    },
    Transition {
        current_status: String,
        requested: BatchStatus,
    },
    RunnerLost {
        status: String,
        updated_at: DateTime<Utc>,
        now: DateTime<Utc>,
    },
    StopWatch {
        interval_seconds: f64,
        statuses: Vec<Option<String>>,
        ticks: Vec<f64>,
    },
    BatchError {
        status_code: i64,
        message: String,
    },
    RowError {
        #[serde(default)]
        status_code: Option<i64>,
        message: String,
    },
}
