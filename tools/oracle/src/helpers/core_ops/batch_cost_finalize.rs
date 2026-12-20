mod support;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::batch_cost_finalize::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_cost_finalize::access::FileContentCall;
use betterlite_core::api::batch_cost_finalize::error::BatchCostFinalizeError;
use betterlite_core::api::batch_cost_finalize::{
    BatchCostFinalize, BatchCostFinalizeInput, BatchCostFinalizeResult, BatchCostUsage,
    BatchRecord, BatchRequestCounts,
};
use betterlite_core::api::batch_output_usage::BatchOutputProvider;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::token_rates::ModelInfo;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use self::support::{NoLookup, Providers, ScriptedFailure, ScriptedFiles};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    batch: BatchView,
    provider: BatchOutputProvider,
    #[serde(default)]
    model_name: Option<String>,
    #[serde(default)]
    model_info: Option<ModelInfo>,
    #[serde(default)]
    litellm_params: Option<JsonObject>,
    disable_output_transformation: bool,
    #[serde(default)]
    files: Vec<FileView>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchView {
    status: String,
    #[serde(default)]
    output_file_id: Option<String>,
    #[serde(default)]
    error_file_id: Option<String>,
    #[serde(default)]
    request_counts: Option<CountsView>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CountsView {
    total: i64,
    completed: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileView {
    file_id: String,
    content: String,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let files = ScriptedFiles::new(&input.files);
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
        let service = BatchCostFinalize {
            limits: ApiLimits::default(),
            settings: Settings {
                disable_output_transformation: input.disable_output_transformation,
            },
            files,
            lookup: &NoLookup,
            resolution: &resolution,
            providers: &Providers,
        };
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let finalize_input = plan(input);
        let outcome = runtime
            .block_on(service.run(&finalize_input))
            .map_err(|error| Box::new(helper_error(&error)))?;
        let (final_batch, result) = match &outcome {
            BatchCostFinalizeResult::Pending => (false, Value::Null),
            BatchCostFinalizeResult::Final(usage) => (true, usage_value(usage)),
        };
        Ok(json!({
            "final": final_batch,
            "result": result,
            "fetches": fetch_values(&service.files.taken()),
        }))
    }
}

fn helper_error(error: &BatchCostFinalizeError<ScriptedFailure>) -> HelperError {
    HelperError {
        class: "BatchCostFinalizeError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    }
}

fn plan(input: &Input) -> BatchCostFinalizeInput {
    BatchCostFinalizeInput {
        batch: BatchRecord {
            status: input.batch.status.clone(),
            output_file_id: input.batch.output_file_id.clone(),
            error_file_id: input.batch.error_file_id.clone(),
            request_counts: input
                .batch
                .request_counts
                .as_ref()
                .map(|counts| BatchRequestCounts {
                    total: counts.total,
                    completed: counts.completed,
                }),
        },
        provider: input.provider,
        model_name: input.model_name.clone(),
        model_info: input.model_info.clone(),
        litellm_params: input.litellm_params.clone().unwrap_or_default(),
    }
}

fn usage_value(usage: &BatchCostUsage) -> Value {
    json!({
        "cost": usage.cost.normalize().to_string(),
        "prompt_cost": usage.prompt_cost.normalize().to_string(),
        "completion_cost": usage.completion_cost.normalize().to_string(),
        "usage": {
            "prompt_tokens": usage.usage.prompt_tokens,
            "completion_tokens": usage.usage.completion_tokens,
            "total_tokens": usage.usage.total_tokens,
        },
        "models": usage.models,
        "successful_requests": usage.successful_requests,
        "failed_requests": usage.failed_requests,
    })
}

fn fetch_values(calls: &[FileContentCall]) -> Value {
    json!(
        calls
            .iter()
            .map(|call| json!({
                "file_id": call.file_id,
                "custom_llm_provider": call.custom_llm_provider,
                "credentials": call.credentials,
            }))
            .collect::<Vec<Value>>()
    )
}
