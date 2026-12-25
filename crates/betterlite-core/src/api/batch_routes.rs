mod tests;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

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
    // any other unified id: Router.acancel_batch on the deployment the id names
    Router {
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
    if ids.unified_batch_id.is_some() {
        return BatchCancelPlan::Router {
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
