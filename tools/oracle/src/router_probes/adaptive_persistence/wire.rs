use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::adaptive_feedback::snapshot::PersistableSessionSnapshot;
use serde::{Deserialize, Serialize};

use crate::router_probes::error::OperationError;

pub(super) type Snapshot = PersistableSessionSnapshot;

// one adaptive persistence run: models, the rows already in the table, and the ordered probe steps
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub router_name: String,
    pub available_models: Vec<String>,
    #[serde(default)]
    pub samples: Vec<String>,
    #[serde(default)]
    pub rows: Vec<RowInput>,
    #[serde(default)]
    pub failing_state_models: Vec<String>,
    #[serde(default)]
    pub failing_session_ids: Vec<String>,
    #[serde(default = "default_one")]
    pub writers: usize,
    pub steps: Vec<Step>,
}

const fn default_one() -> usize {
    1
}

// a persisted delta row as text, so an unknown request type reaches the loader and is skipped
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RowInput {
    pub request_type: String,
    pub model_name: String,
    pub alpha: String,
    pub beta: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Step {
    Start {
        #[serde(default)]
        writer: usize,
    },
    AddState {
        #[serde(default)]
        writer: usize,
        request_type: RequestType,
        model_name: String,
        delta_alpha: String,
        delta_beta: String,
    },
    AddStateBulk {
        #[serde(default)]
        writer: usize,
        prefix: String,
        count: usize,
        request_type: RequestType,
        delta_alpha: String,
        delta_beta: String,
    },
    AddSession {
        #[serde(default)]
        writer: usize,
        snapshot: Snapshot,
    },
    FlushState {
        #[serde(default)]
        writer: usize,
    },
    FlushSessions {
        #[serde(default)]
        writer: usize,
    },
    Load {
        #[serde(default)]
        writer: usize,
    },
    Dump {
        #[serde(default)]
        writer: usize,
    },
    Select {
        #[serde(default)]
        writer: usize,
        request_type: RequestType,
    },
    Advance {
        millis: u64,
    },
}

// the wire name of a step and the writer it runs on, read from one match over the step
pub(super) type StepMeta = (&'static str, usize);

impl Step {
    pub(super) const fn meta(&self) -> StepMeta {
        match self {
            Self::Start { writer } => ("start", *writer),
            Self::AddState { writer, .. } => ("add_state", *writer),
            Self::AddStateBulk { writer, .. } => ("add_state_bulk", *writer),
            Self::AddSession { writer, .. } => ("add_session", *writer),
            Self::FlushState { writer } => ("flush_state", *writer),
            Self::FlushSessions { writer } => ("flush_sessions", *writer),
            Self::Load { writer } => ("load", *writer),
            Self::Dump { writer } => ("dump", *writer),
            Self::Select { writer, .. } => ("select", *writer),
            Self::Advance { .. } => ("advance", 0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    pub flush_interval_seconds: u64,
    pub steps: Vec<StepOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepOutput {
    pub kind: String,
    pub state_pending: usize,
    pub session_pending: usize,
    pub max_state_seen: usize,
    pub max_session_seen: usize,
    pub flushed: usize,
    pub db_state_count: usize,
    pub db_session_count: usize,
    pub state_writes: usize,
    pub session_writes: usize,
    pub create_fields: Vec<String>,
    pub update_fields: Vec<String>,
    pub state_rows: Vec<StateRowOutput>,
    pub session_rows: Vec<Snapshot>,
    pub cells: Vec<CellOutput>,
    pub selected: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateRowOutput {
    pub request_type: String,
    pub model_name: String,
    pub alpha: String,
    pub beta: String,
    pub total_samples: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellOutput {
    pub request_type: String,
    pub model: String,
    pub alpha: String,
    pub beta: String,
    pub samples: u64,
    pub quality_mean: String,
}

// six-decimal wire signals: a finite float is the Python `:.6f` text, and a non-finite one is named
pub(super) fn signal(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value == f64::INFINITY {
        return "inf".to_owned();
    }
    if value == f64::NEG_INFINITY {
        return "-inf".to_owned();
    }
    format!("{value:.6}")
}

pub(super) fn number(text: &str, field: &str) -> Result<f64, OperationError> {
    text.parse::<f64>()
        .map_err(|_error| OperationError::InvalidRequest {
            message: format!("{field} is not a number: {text}"),
        })
}
