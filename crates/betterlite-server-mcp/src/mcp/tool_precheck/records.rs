use std::sync::{Mutex, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_records::sync::sync_log_target;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrails::hook_execution::bridge::metadata_buckets;
use serde::Serialize;
use thiserror::Error;

// LiteLLM hands the hook its logging object; betterlite hands it the same fields as a JSON snapshot
#[derive(Serialize)]
struct LoggerSnapshot<'snapshot> {
    litellm_params: &'snapshot JsonValue,
    model_call_details: ModelCallDetails<'snapshot>,
}

#[derive(Serialize)]
struct ModelCallDetails<'snapshot> {
    litellm_params: &'snapshot JsonValue,
}

// the request's logger, as far as an MCP guardrail evaluation needs it: a JSON snapshot and the record copy
pub trait RequestLogger: Send + Sync {
    fn data(&self) -> Result<JsonValue, RecordError>;
    fn sync_records(&self, data: &JsonMap) -> Result<(), RecordError>;
}

#[derive(Debug, Error)]
pub enum RecordError {
    #[error("the request metadata could not be read as guardrail values")]
    Buckets(#[source] serde_json::Error),
    #[error("the guardrail log target could not be written as JSON")]
    Target(#[source] serde_json::Error),
}

pub struct GuardrailLogWriter {
    pub target: Mutex<GuardrailLogTarget>,
}

impl GuardrailLogWriter {
    #[must_use]
    pub fn snapshot(&self) -> GuardrailLogTarget {
        self.target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RequestLogger for GuardrailLogWriter {
    fn data(&self) -> Result<JsonValue, RecordError> {
        let target = self.target.lock().unwrap_or_else(PoisonError::into_inner);
        let params = serde_json::to_value(&target.litellm_params).map_err(RecordError::Target)?;
        let model_params =
            serde_json::to_value(&target.model_call_params).map_err(RecordError::Target)?;
        drop(target);
        let snapshot = LoggerSnapshot {
            litellm_params: &params,
            model_call_details: ModelCallDetails {
                litellm_params: &model_params,
            },
        };
        serde_json::to_value(snapshot).map_err(RecordError::Target)
    }

    fn sync_records(&self, data: &JsonMap) -> Result<(), RecordError> {
        let buckets = metadata_buckets(data).map_err(RecordError::Buckets)?;
        let mut target = self.target.lock().unwrap_or_else(PoisonError::into_inner);
        sync_log_target(&buckets, &mut target);
        Ok(())
    }
}

// LiteLLM's _record_mcp_guardrail_evaluations: only the decision records move, and a failure must never replace a block
pub fn record_guardrail_evals(data: &JsonMap, logging: Option<&dyn RequestLogger>) {
    let Some(recorder) = logging else {
        return;
    };
    if let Err(error) = recorder.sync_records(data) {
        tracing::warn!("Failed to record MCP guardrail evaluation for logging: {error}");
    }
}
