use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_records::sync::sync_log_target;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrails::hook_execution::bridge::metadata_buckets;
use serde_json::json;
use thiserror::Error;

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
    target: Mutex<GuardrailLogTarget>,
}

impl GuardrailLogWriter {
    #[must_use]
    pub fn new(target: GuardrailLogTarget) -> Self {
        Self {
            target: Mutex::new(target),
        }
    }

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
        let params = params_json(&target.litellm_params)?;
        let model_params = params_json(&target.model_call_params)?;
        Ok(json!({
            "litellm_params": params,
            "model_call_details": {"litellm_params": model_params},
        }))
    }

    fn sync_records(&self, data: &JsonMap) -> Result<(), RecordError> {
        let buckets = metadata_buckets(data).map_err(RecordError::Buckets)?;
        let mut target = self.target.lock().unwrap_or_else(PoisonError::into_inner);
        sync_log_target(&buckets, &mut target);
        Ok(())
    }
}

fn params_json(
    params: &Option<BTreeMap<String, GuardrailValue>>,
) -> Result<JsonValue, RecordError> {
    serde_json::to_value(params).map_err(RecordError::Target)
}

// LiteLLM's _record_mcp_guardrail_evaluations: only the decision records move, and a failure must never replace a block
pub fn record_guardrail_evals(data: &JsonMap, logging: Option<&dyn RequestLogger>) {
    let Some(logging) = logging else {
        return;
    };
    if let Err(error) = logging.sync_records(data) {
        tracing::warn!("Failed to record MCP guardrail evaluation for logging: {error}");
    }
}
