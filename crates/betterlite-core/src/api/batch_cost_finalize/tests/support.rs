use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Debug};
use std::future::{Future, ready};
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::batch_cost_finalize::Settings;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::token_rates::ModelInfo;
use betterlite_models::usage_sum::Usage as SummedUsage;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tracing::field::{Field, Visit};
use tracing::subscriber::with_default;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

use crate::api::api_boundaries::ApiLimits;
use crate::api::batch_cost_finalize::access::{FileContentCall, ManagedFileContent};
use crate::api::batch_cost_finalize::error::BatchCostFinalizeError;
use crate::api::batch_cost_finalize::providers::BatchCostProviders;
use crate::api::batch_cost_finalize::{
    BatchCostFinalize, BatchCostFinalizeInput, BatchCostFinalizeResult, BatchRecord,
    BatchRequestCounts,
};
use crate::api::batch_output_usage::pricing::BatchRowPricer;
use crate::api::batch_output_usage::{
    BatchOutputProvider, BatchOutputProviders, ConverseUsageOutcome, VertexRowStats,
};

pub(super) const SUCCESS_LINE: &str = r#"{"custom_id":"a","response":{"status_code":200,"body":{"model":"gpt-4o","usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}}}"#;
pub(super) const FAILED_LINE: &str =
    r#"{"custom_id":"b","response":{"status_code":400,"body":{"error":{"message":"rejected"}}}}"#;
pub(super) const NATIVE_ROW: &str = r#"{"request":{"contents":[]},"response":{"model":"gemini-native","usage":{"prompt_tokens":10,"completion_tokens":5}}}"#;

// Every case supplies its own prices, so the published table never answers here.
struct NoLookup;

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
        _model_info: Option<&ModelInfo>,
        _pricer: &dyn BatchRowPricer,
    ) -> Option<VertexRowStats> {
        native_row_stats(row, model_name)
    }
}

impl BatchCostProviders for Providers {
    // a native vertex row carries the request it answered, and the standard rows wrap theirs in a response body
    fn is_native_vertex_output_row(&self, row: &Json) -> bool {
        match row {
            Json::Object(fields) => fields.contains_key("request"),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => false,
        }
    }
}

fn native_row_stats(row: &Json, model_name: Option<&str>) -> Option<VertexRowStats> {
    let Json::Object(fields) = row else {
        return None;
    };
    let Some(Json::Object(response)) = fields.get("response") else {
        return None;
    };
    let Some(Json::Object(usage_fields)) = response.get("usage") else {
        return None;
    };
    let prompt_tokens = token_count(usage_fields.get("prompt_tokens"));
    let completion_tokens = token_count(usage_fields.get("completion_tokens"));
    let usage = totals(
        prompt_tokens,
        completion_tokens,
        prompt_tokens.saturating_add(completion_tokens),
    );
    let mut model = model_name.map(str::to_owned);
    if let Some(Json::Text(name)) = response.get("model") {
        model = Some(name.clone());
    }
    Some(VertexRowStats {
        total_tokens: usage.total_tokens,
        usage,
        model,
        prompt_cost: Decimal::ZERO,
        completion_cost: Decimal::ZERO,
    })
}

fn token_count(value: Option<&Json>) -> i64 {
    let Some(Json::Number(number)) = value else {
        return 0;
    };
    number.as_i64().unwrap_or_default()
}

pub(super) const fn totals(
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
) -> SummedUsage {
    SummedUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        prompt_tokens_details: None,
        completion_tokens_details: None,
        numeric_extras: BTreeMap::new(),
    }
}

pub(super) fn batch_model_info() -> ModelInfo {
    serde_json::from_str(
        r#"{"input_cost_per_token_batches":0.5,"output_cost_per_token_batches":0.25}"#,
    )
    .expect("the batch rates decode")
}

pub(super) fn input(
    status: &str,
    output_file_id: Option<&str>,
    error_file_id: Option<&str>,
    request_counts: Option<(i64, i64)>,
) -> BatchCostFinalizeInput {
    BatchCostFinalizeInput {
        batch: BatchRecord {
            status: status.to_owned(),
            output_file_id: output_file_id.map(str::to_owned),
            error_file_id: error_file_id.map(str::to_owned),
            request_counts: request_counts
                .map(|(total, completed)| BatchRequestCounts { total, completed }),
        },
        provider: BatchOutputProvider::Openai,
        model_name: None,
        model_info: None,
        litellm_params: JsonObject::new(),
    }
}

pub(super) fn vertex_input(model_name: Option<&str>) -> BatchCostFinalizeInput {
    let mut input = input("completed", Some("file-out"), None, Some((1, 1)));
    input.provider = BatchOutputProvider::VertexAi;
    input.model_name = model_name.map(str::to_owned);
    input.model_info = Some(batch_model_info());
    input
}

#[derive(Debug)]
pub(super) struct FileReadError(String);

impl fmt::Display for FileReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "no content is scripted for `{}`", self.0)
    }
}

impl std::error::Error for FileReadError {}

pub(super) struct ScriptedFiles {
    contents: BTreeMap<String, Vec<u8>>,
    calls: Mutex<Vec<FileContentCall>>,
}

impl ScriptedFiles {
    pub(super) fn new(contents: &[(&str, &str)]) -> Self {
        Self {
            contents: contents
                .iter()
                .map(|(id, text)| ((*id).to_owned(), text.as_bytes().to_vec()))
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
    type Error = FileReadError;

    fn content(
        &self,
        call: &FileContentCall,
    ) -> impl Future<Output = Result<Vec<u8>, FileReadError>> + Send {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.clone());
        let answer = self
            .contents
            .get(&call.file_id)
            .cloned()
            .ok_or_else(|| FileReadError(call.file_id.clone()));
        ready(answer)
    }
}

pub(super) struct Outcome {
    pub(super) result: Result<BatchCostFinalizeResult, BatchCostFinalizeError<FileReadError>>,
    pub(super) calls: Vec<FileContentCall>,
}

pub(super) async fn finalize(
    input: &BatchCostFinalizeInput,
    settings: Settings,
    contents: &[(&str, &str)],
) -> Outcome {
    let files = ScriptedFiles::new(contents);
    let catalog = ModelCatalog::default();
    let names = BTreeSet::new();
    let environment = BTreeMap::new();
    let resolution = ResolutionContext {
        catalog: &catalog,
        known_model_names: &names,
        custom_providers: &names,
        environment: &environment,
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let lookup = NoLookup;
    let providers = Providers;
    let service = BatchCostFinalize {
        limits: ApiLimits::default(),
        settings,
        files,
        lookup: &lookup,
        resolution: &resolution,
        providers: &providers,
    };
    let result = service.run(input).await;
    Outcome {
        result,
        calls: service.files.taken(),
    }
}

#[derive(Clone, Default)]
pub(super) struct CapturedLogs(Arc<Mutex<Vec<(Level, String)>>>);

impl CapturedLogs {
    fn take(&self) -> Vec<(Level, String)> {
        match self.0.lock() {
            Ok(mut entries) => mem::take(&mut entries),
            Err(poisoned) => mem::take(&mut poisoned.into_inner()),
        }
    }
}

#[derive(Default)]
struct CapturedMessage(String);

impl Visit for CapturedMessage {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            value.clone_into(&mut self.0);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<Inner: Subscriber> Layer<Inner> for CapturedLogs {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, Inner>) {
        let mut message = CapturedMessage::default();
        event.record(&mut message);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((*event.metadata().level(), message.0));
    }
}

pub(super) fn captured(
    input: &BatchCostFinalizeInput,
    settings: Settings,
    contents: &[(&str, &str)],
) -> (Outcome, Vec<(Level, String)>) {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::registry().with(logs.clone());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the test runtime builds");
    let outcome = with_default(subscriber, || {
        runtime.block_on(finalize(input, settings, contents))
    });
    (outcome, logs.take())
}

pub(super) fn logged(logs: &[(Level, String)], level: Level, message: &str) -> bool {
    logs.iter()
        .any(|(entry_level, entry)| *entry_level == level && entry.starts_with(message))
}
