use serde::Serialize;

use super::BatchInputLine;
use super::row::RowErrorEnvelope;
use super::transition::BatchStatus;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ExecutedBatchInputResult {
    Provider {
        provider: Option<String>,
    },
    Upstream {
        upstream: Option<UpstreamValue>,
    },
    ProviderFor {
        provider: Option<String>,
    },
    ResolveProvider {
        provider: Option<String>,
    },
    Decoded {
        line: BatchInputLine,
    },
    DecodeRefused,
    ParseLines {
        lines: Vec<BatchInputLine>,
    },
    ParseInvalid {
        line_number: Option<usize>,
    },
    Transition {
        status: BatchStatus,
    },
    RunnerLost {
        lost: bool,
    },
    StopWatch {
        stopped: Vec<bool>,
        loads: usize,
    },
    BatchError {
        status: i64,
        #[serde(rename = "type")]
        error_type: String,
        param: Option<String>,
        code: String,
    },
    RowError {
        status_code: i64,
        body: RowErrorEnvelope,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpstreamValue {
    pub api_base: String,
    pub api_key: Option<String>,
}
