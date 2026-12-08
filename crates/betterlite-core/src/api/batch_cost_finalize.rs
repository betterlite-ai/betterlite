use std::collections::BTreeMap;

use betterlite_config::sections::batch_cost_finalize::Settings;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::token_rates::ModelInfo;
use betterlite_models::usage_sum::Usage as SummedUsage;
use rust_decimal::Decimal;
use serde::Deserialize;

use self::access::ManagedFileContent;
use self::error::BatchCostFinalizeError;
use self::fetch::{count_error_file_failed_requests, fetch_output_file_content};
use self::providers::{BatchCostProviders, uses_native_vertex_output};
use crate::api::api_boundaries::ApiLimits;
use crate::api::batch_output_usage::decode::DecodedBatchLine;
use crate::api::batch_output_usage::error::BatchResult;
use crate::api::batch_output_usage::{
    BatchOutputContent, BatchOutputProvider, BatchOutputUsage, BatchOutputUsageInput,
    BatchOutputUsageRequest, BatchOutputUsageResult, BatchVertexUsageRequest,
    decode_batch_output_usage,
};
use crate::cost::batch_status::{BatchCostStatus, RequestCounts, batch_cost_is_final};

pub mod access;
pub mod error;
mod fetch;
pub mod providers;
mod tests;

// the fields of the batch's retrieve response that decide its cost: its status, the file to read, and the counts proving no line succeeded
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRecord {
    pub status: String,
    #[serde(default)]
    pub output_file_id: Option<String>,
    #[serde(default)]
    pub error_file_id: Option<String>,
    #[serde(default)]
    pub request_counts: Option<BatchRequestCounts>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRequestCounts {
    pub total: i64,
    pub completed: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchCostFinalizeInput {
    pub batch: BatchRecord,
    pub provider: BatchOutputProvider,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub model_info: Option<ModelInfo>,
    #[serde(default)]
    pub litellm_params: JsonObject,
}

// the pending-versus-final split: a batch still in flight is not priced yet, so its spend row waits for the retrieve that finalizes it
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchCostFinalizeResult {
    Pending,
    Final(Box<BatchCostUsage>),
}

// BatchCostUsageResult: the cost, usage and per-line pass/fail counts one finalizing retrieve accounts for
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchCostUsage {
    pub cost: Decimal,
    pub prompt_cost: Decimal,
    pub completion_cost: Decimal,
    pub usage: SummedUsage,
    pub models: Vec<String>,
    pub successful_requests: usize,
    pub failed_requests: usize,
}

impl BatchCostUsage {
    // the completed batch with no output file prices nothing; only the error file's failures are counted
    #[must_use]
    pub const fn empty(failed_requests: usize) -> Self {
        Self {
            cost: Decimal::ZERO,
            prompt_cost: Decimal::ZERO,
            completion_cost: Decimal::ZERO,
            usage: SummedUsage {
                prompt_tokens: 0,
                completion_tokens: 0,
                total_tokens: 0,
                prompt_tokens_details: None,
                completion_tokens_details: None,
                numeric_extras: BTreeMap::new(),
            },
            models: Vec::new(),
            successful_requests: 0,
            failed_requests,
        }
    }
}

pub struct BatchCostFinalize<'deps, Files, Lookup, Providers> {
    pub limits: ApiLimits,
    pub settings: Settings,
    pub files: Files,
    pub lookup: &'deps Lookup,
    pub resolution: &'deps ResolutionContext<'deps>,
    pub providers: &'deps Providers,
}

impl<Files, Lookup, Providers> BatchCostFinalize<'_, Files, Lookup, Providers>
where
    Files: ManagedFileContent,
    Lookup: PriceLookup + Sync,
    Providers: BatchCostProviders,
{
    pub async fn run(
        &self,
        input: &BatchCostFinalizeInput,
    ) -> Result<BatchCostFinalizeResult, BatchCostFinalizeError<Files::Error>> {
        if !batch_cost_is_final(cost_status(input)) {
            return Ok(BatchCostFinalizeResult::Pending);
        }
        if input.batch.output_file_id.is_none() {
            let failed_requests = count_error_file_failed_requests(&self.files, input).await;
            return Ok(BatchCostFinalizeResult::Final(Box::new(
                BatchCostUsage::empty(failed_requests),
            )));
        }
        let content = fetch_output_file_content(&self.files, input).await?;
        let error_failed_requests = count_error_file_failed_requests(&self.files, input).await;
        let entries = output_entries(&content, &self.limits)?;
        let native_vertex = uses_native_vertex_output(
            input.provider,
            input.model_name.as_deref(),
            entries.first(),
            self.settings.disable_output_transformation,
            self.providers,
        );
        let mut usage = batch_cost_usage(self.cost_usage(input, entries, native_vertex)?);
        usage.failed_requests = usage.failed_requests.saturating_add(error_failed_requests);
        Ok(BatchCostFinalizeResult::Final(Box::new(usage)))
    }

    fn cost_usage(
        &self,
        input: &BatchCostFinalizeInput,
        entries: Vec<Json>,
        native_vertex: bool,
    ) -> BatchResult<BatchOutputUsageResult> {
        let model_name = input.model_name.clone();
        let model_info = input.model_info.clone();
        let content = BatchOutputContent::Lines { lines: entries };
        let usage_input = if native_vertex {
            BatchOutputUsageInput::VertexUsage(BatchVertexUsageRequest {
                model_name,
                model_info,
                content,
            })
        } else {
            BatchOutputUsageInput::OutputUsage(BatchOutputUsageRequest {
                provider: input.provider,
                model_name,
                model_info,
                content,
            })
        };
        let service = BatchOutputUsage {
            limits: self.limits,
            lookup: self.lookup,
            resolution: self.resolution,
            providers: self.providers,
        };
        service.run(&usage_input)
    }
}

fn cost_status(input: &BatchCostFinalizeInput) -> BatchCostStatus<'_> {
    BatchCostStatus {
        status: &input.batch.status,
        output_file_id: input.batch.output_file_id.as_deref(),
        request_counts: input.batch.request_counts.map(|counts| RequestCounts {
            total: counts.total,
            completed: counts.completed,
        }),
    }
}

// _iter_batch_output_entries: a malformed or non-object line is skipped with a warning, so one bad line never aborts the batch
fn output_entries(content: &[u8], limits: &ApiLimits) -> BatchResult<Vec<Json>> {
    let mut entries = Vec::new();
    for line in decode_batch_output_usage(content, limits)? {
        match line {
            DecodedBatchLine::Entry(entry) => entries.push(entry),
            DecodedBatchLine::Malformed { message } => {
                tracing::warn!(error = message, "skipping malformed batch output line");
            }
            DecodedBatchLine::NonObject { kind } => {
                tracing::warn!(kind = kind, "skipping non-object batch output line");
            }
        }
    }
    Ok(entries)
}

fn batch_cost_usage(result: BatchOutputUsageResult) -> BatchCostUsage {
    BatchCostUsage {
        cost: result.cost,
        prompt_cost: result.prompt_cost,
        completion_cost: result.completion_cost,
        usage: result.usage,
        models: result.models,
        successful_requests: result.successful_requests,
        failed_requests: result.failed_requests,
    }
}
