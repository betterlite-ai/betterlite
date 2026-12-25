use std::io::Error as IoError;
use std::sync::PoisonError;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use betterlite_core::api::executed_batch_input::row::RowFailure;
use betterlite_core::api::executed_batch_runner::ports::{
    BatchCreated, BatchMetrics, BatchRouter, IdSource, RouterMethod, RunnerClock, WallTime,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchStatus;
use chrono::{DateTime, Utc};

use super::super::events::{Event, UploadedLine, UploadedResponse};
use super::Scripted;

#[async_trait]
impl BatchRouter for Scripted {
    fn model_ids(&self, model_name: &str) -> Vec<String> {
        self.record(Event::ModelIds {
            model_name: model_name.to_owned(),
        });
        Vec::new()
    }

    fn reject_body(&self, _body: &JsonObject, _model: &str) -> Option<String> {
        None
    }

    fn supports(&self, method: RouterMethod) -> bool {
        match method {
            RouterMethod::Completion | RouterMethod::Embedding => true,
            RouterMethod::TextCompletion | RouterMethod::Responses => false,
        }
    }

    async fn dispatch(
        &self,
        method: RouterMethod,
        params: &JsonObject,
    ) -> Result<Json, RowFailure> {
        self.record(Event::Router {
            method,
            params: params.clone(),
        });
        let answer = self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .flatten();
        let Some(body) = answer else {
            return Err(RowFailure {
                status_code: None,
                error_type: "RuntimeError".to_owned(),
                message: "the provider refused this row".to_owned(),
            });
        };
        Ok(Json::Object(body))
    }
}

impl RunnerClock for Scripted {
    fn wall_time(&self) -> WallTime {
        let seconds = {
            let mut wall = self.wall.lock().unwrap_or_else(PoisonError::into_inner);
            if wall.len() > 1 {
                wall.pop_front().unwrap_or(0.0_f64)
            } else {
                wall.front().copied().unwrap_or(0.0_f64)
            }
        };
        let duration = StdDuration::try_from_secs_f64(seconds).unwrap_or(StdDuration::ZERO);
        WallTime {
            seconds,
            whole_seconds: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        }
    }

    fn utc_now(&self) -> DateTime<Utc> {
        self.utc_now
    }

    fn monotonic_seconds(&self) -> f64 {
        0.0
    }
}

impl BatchMetrics for Scripted {
    fn record_batch_created(&self, _created: BatchCreated<'_>) {}
}

impl IdSource for Scripted {
    fn next_hex(&self) -> String {
        "0123456789abcdef0123456789abcdef".to_owned()
    }
}

// the batch ids the runner mints are random, so every litellm_batch_<32 hex> becomes one placeholder
pub(super) fn masked_batch_id(identifier: &str) -> String {
    const PREFIX: &str = "litellm_batch_";
    let mut masked = String::with_capacity(identifier.len());
    let mut rest = identifier;
    while let Some(at) = rest.find(PREFIX) {
        masked.push_str(rest.get(..at).unwrap_or_default());
        let after = rest
            .get(at.saturating_add(PREFIX.len())..)
            .unwrap_or_default();
        let hex_length = after
            .bytes()
            .take_while(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            .count();
        if hex_length >= 32 {
            masked.push_str("litellm_batch_<hex>");
            rest = after.get(32..).unwrap_or_default();
        } else {
            masked.push_str(PREFIX);
            rest = after;
        }
    }
    masked.push_str(rest);
    masked
}

// the result-line ids are uuid4().hex[:24], so the prefix stays and the 24 hex characters become one placeholder
pub(super) fn masked_result_id(identifier: &str) -> String {
    if identifier.starts_with("batch_req_") {
        "batch_req_<hex>".to_owned()
    } else if identifier.starts_with("req_") {
        "req_<hex>".to_owned()
    } else {
        identifier.to_owned()
    }
}

// one uploaded JSONL line with its minted ids read back and masked
pub(super) fn masked_line(line: UploadedLine) -> UploadedLine {
    UploadedLine {
        id: masked_result_id(&line.id),
        custom_id: line.custom_id,
        response: line.response.map(|response| UploadedResponse {
            status_code: response.status_code,
            request_id: masked_result_id(&response.request_id),
            body: response.body,
        }),
        error: line.error,
    }
}

pub(super) fn uploaded_lines(content: &[u8]) -> Result<Vec<UploadedLine>, IoError> {
    let mut lines = Vec::new();
    for raw in content.split(|byte| *byte == b'\n') {
        if raw.is_empty() {
            continue;
        }
        let line = serde_json::from_slice::<UploadedLine>(raw).map_err(IoError::other)?;
        lines.push(masked_line(line));
    }
    Ok(lines)
}

pub(super) const fn status_text(status: BatchStatus) -> &'static str {
    match status {
        BatchStatus::Validating => "validating",
        BatchStatus::Failed => "failed",
        BatchStatus::InProgress => "in_progress",
        BatchStatus::Finalizing => "finalizing",
        BatchStatus::Completed => "completed",
        BatchStatus::Expired => "expired",
        BatchStatus::Cancelling => "cancelling",
        BatchStatus::Cancelled => "cancelled",
    }
}
