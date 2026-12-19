use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::mem;
use std::sync::{Mutex, PoisonError};

use betterlite_core::api::batch_cost_finalize::access::{FileContentCall, ManagedFileContent};
use betterlite_core::api::batch_cost_finalize::providers::BatchCostProviders;
use betterlite_core::api::batch_output_usage::pricing::BatchRowPricer;
use betterlite_core::api::batch_output_usage::{
    BatchOutputProviders, ConverseUsageOutcome, VertexRowStats,
};
use betterlite_models::decisions::Json;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::token_cost::GenericCostResult;
use betterlite_models::token_cost::error::TokenCostError;
use betterlite_models::token_rates::ModelInfo;
use betterlite_models::usage_sum::Usage as SummedUsage;
use betterlite_vertex::gemini_usage::usage::calculate_usage;
use betterlite_vertex::vertex_batch_records::rows::{
    RowCostCalculator, is_native_batch_row, native_vertex_batch_row_stats,
};
use indexmap::IndexMap;

use super::FileView;

#[derive(Debug, thiserror::Error)]
#[error("no content is scripted for `{file_id}`")]
pub(super) struct ScriptedFailure {
    file_id: String,
}

pub(super) struct ScriptedFiles {
    contents: BTreeMap<String, Vec<u8>>,
    calls: Mutex<Vec<FileContentCall>>,
}

impl ScriptedFiles {
    pub(super) fn new(files: &[FileView]) -> Self {
        Self {
            contents: files
                .iter()
                .map(|file| (file.file_id.clone(), file.content.as_bytes().to_vec()))
                .collect(),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn taken(&self) -> Vec<FileContentCall> {
        match self.calls.lock() {
            Ok(mut calls) => mem::take(&mut calls),
            Err(poisoned) => mem::take(&mut poisoned.into_inner()),
        }
    }
}

impl ManagedFileContent for ScriptedFiles {
    type Error = ScriptedFailure;

    fn content(
        &self,
        call: &FileContentCall,
    ) -> impl Future<Output = Result<Vec<u8>, ScriptedFailure>> + Send {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.clone());
        let answer = self
            .contents
            .get(&call.file_id)
            .cloned()
            .ok_or_else(|| ScriptedFailure {
                file_id: call.file_id.clone(),
            });
        ready(answer)
    }
}

// Every batch case supplies its own prices, so the public table never answers here.
pub(super) struct NoLookup;

impl PriceLookup for NoLookup {
    fn effective_model_info(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        None
    }

    fn raw_cost_map_entry(&self, _key: &str) -> Option<PriceRecord> {
        None
    }

    fn effective_priced_model(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        None
    }
}

struct PricerBridge<'pricer>(&'pricer dyn BatchRowPricer);

impl RowCostCalculator for PricerBridge<'_> {
    fn calculate(
        &self,
        usage: &SummedUsage,
        model: &str,
        custom_llm_provider: &str,
        model_info: Option<&ModelInfo>,
    ) -> Result<GenericCostResult, TokenCostError> {
        let Some(cost) = self
            .0
            .price(usage, model, custom_llm_provider, model_info)
            .ok()
        else {
            return Err(TokenCostError::UnknownModel);
        };
        Ok(GenericCostResult {
            prompt_cost: cost.prompt_cost,
            completion_cost: cost.completion_cost,
        })
    }
}

// The pinned provider literal excludes bedrock, so the adapter's bedrock seams answer nothing.
pub(super) struct Providers;

impl BatchOutputProviders for Providers {
    fn bedrock_embedding_usage(
        &self,
        _response_body: &IndexMap<String, Json>,
    ) -> Option<SummedUsage> {
        None
    }

    fn bedrock_converse_usage(&self, _usage: &Json) -> ConverseUsageOutcome {
        ConverseUsageOutcome::NotConverse
    }

    fn vertex_row_stats(
        &self,
        row: &Json,
        model_name: Option<&str>,
        model_info: Option<&ModelInfo>,
        pricer: &dyn BatchRowPricer,
    ) -> Option<VertexRowStats> {
        native_vertex_batch_row_stats(
            row,
            model_name,
            model_info,
            calculate_usage,
            &PricerBridge(pricer),
        )
        .ok()
        .flatten()
        .map(|native| VertexRowStats {
            usage: native.usage,
            total_tokens: native.total_tokens,
            model: native.model,
            prompt_cost: native.prompt_cost,
            completion_cost: native.completion_cost,
        })
    }
}

impl BatchCostProviders for Providers {
    fn is_native_vertex_output_row(&self, row: &Json) -> bool {
        is_native_batch_row(row)
    }
}
