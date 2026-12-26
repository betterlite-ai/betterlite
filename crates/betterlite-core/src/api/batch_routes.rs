mod tests;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::api::batch_provider_cancel::{BatchProviderCancelInput, CancelBatchCall, CancelCall};
use crate::api::batch_read_routes::input::picked;
use crate::api::batch_read_routes::{BatchReadIds, provider_choice};
use crate::api::file_routing_ids::error::FileRoutingIdsError;
use crate::api::file_routing_ids::legacy::unified_batch_id;

pub const MODEL_OPERATION_CONTEXT: &str = "batch cancellation (batch created with model)";

// the path, the body's custom_llm_provider, the custom-llm-provider header and the custom_llm_provider query, in cancel_batch's order
#[derive(Debug, Clone, Default)]
pub struct BatchCancelProviders {
    pub path: Option<String>,
    pub body: Option<String>,
    pub header: Option<String>,
    pub query: Option<String>,
}

// cancel_batch's branches in its own order
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchCancelPlan {
    // scenario 1: the id carries its model, whose credentials cancel the batch
    Model {
        model: String,
    },
    // a LiteLLM-executed unified id: the executed batch runner, which the MIT build cannot load
    Executed,
    // any other unified id, decoded: Router.acancel_batch on the deployment the id names
    Router {
        unified: String,
        model_id: Option<String>,
    },
    // scenario 3: the first truthy provider source, else openai, over its own environment
    Provider {
        requested: Option<String>,
        provider: String,
    },
}

#[must_use]
pub fn plan(ids: &BatchReadIds, providers: BatchCancelProviders) -> BatchCancelPlan {
    if let Some(model) = &ids.model_from_id {
        return BatchCancelPlan::Model {
            model: model.clone(),
        };
    }
    if ids.executed {
        return BatchCancelPlan::Executed;
    }
    if let Some(unified) = &ids.unified_batch_id {
        return BatchCancelPlan::Router {
            unified: unified.clone(),
            model_id: ids.unified_model_id.clone(),
        };
    }
    let BatchCancelProviders {
        path,
        body,
        header,
        query,
    } = providers;
    let (requested, provider) = provider_choice([path, body, header], query);
    BatchCancelPlan::Provider {
        requested,
        provider,
    }
}

// data["model"] is the unified id's deployment, then data["batch_id"] the provider id the unified id carries
pub fn routed_cancel_data(
    data: &mut JsonObject,
    unified: &str,
    model_id: &str,
) -> Result<(), FileRoutingIdsError> {
    data.insert("model".to_owned(), Json::Text(model_id.to_owned()));
    let batch_id = unified_batch_id(unified)?;
    data.insert("batch_id".to_owned(), Json::Text(batch_id));
    Ok(())
}

// acancel_batch's own keywords; every other key of the merged map stays behind
const KEYWORDS: [&str; 4] = ["batch_id", "model", "extra_headers", "extra_body"];

// the GenericLiteLLMParams fields cancel_batch reads from the same kwargs
const PARAMS: [&str; 15] = [
    "api_base",
    "api_key",
    "api_version",
    "organization",
    "vertex_project",
    "vertex_location",
    "vertex_credentials",
    "azure_ad_token",
    "aws_region_name",
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "timeout",
    "request_timeout",
    "max_retries",
];

// acancel_batch(custom_llm_provider=provider, **data): its keywords and params are taken by name, never the whole map
pub fn cancel_input(
    data: &JsonObject,
    provider: &str,
) -> Result<BatchProviderCancelInput, serde_json::Error> {
    let mut input = picked(data, &KEYWORDS);
    input.insert("provider".to_owned(), Json::Text(provider.to_owned()));
    input.insert("params".to_owned(), Json::Object(picked(data, &PARAMS)));
    // a value pass keeps the untagged timeout readable whatever number shape it holds
    let mut call: CancelBatchCall =
        serde_json::to_value(&input).and_then(serde_json::from_value)?;
    // **data binds model to acancel_batch's own parameter, so its kwargs never hold one
    call.call = CancelCall::Async {
        model_in_kwargs: None,
    };
    Ok(BatchProviderCancelInput::Cancel(Box::new(call)))
}
