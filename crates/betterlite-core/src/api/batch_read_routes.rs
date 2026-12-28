pub mod input;
mod tests;

use crate::api::batch_create_route::DEFAULT_PROVIDER;
use crate::api::file_routing_ids::legacy::{is_litellm_executed_batch, unified_batch_model_id};
use crate::api::file_routing_ids::routing::decode_model_from_file_id;
use crate::api::file_upload_options::managed::MANAGED_FILE_ID_PREFIX;
use crate::api::managed_resource_ids::is_base64_encoded_unified_id;

pub const MODEL_OPERATION_CONTEXT: &str = "batch retrieval (batch created with model)";

// what retrieve_batch reads off the addressed id: an embedded model, the decoded unified id and its deployment
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchReadIds {
    pub model_from_id: Option<String>,
    pub unified_batch_id: Option<String>,
    pub unified_model_id: Option<String>,
    pub executed: bool,
}

impl BatchReadIds {
    #[must_use]
    pub fn of(batch_id: &str) -> Self {
        let unified_batch_id = is_base64_encoded_unified_id(batch_id, MANAGED_FILE_ID_PREFIX);
        let unified_model_id = unified_batch_id.as_deref().and_then(unified_batch_model_id);
        let executed = unified_batch_id
            .as_deref()
            .is_some_and(is_litellm_executed_batch);
        Self {
            model_from_id: decode_model_from_file_id(batch_id),
            unified_batch_id,
            unified_model_id,
            executed,
        }
    }
}

// the path, the custom-llm-provider header and the custom_llm_provider query; a body never names the provider here
#[derive(Debug, Clone, Default)]
pub struct BatchReadProviders {
    pub path: Option<String>,
    pub header: Option<String>,
    pub query: Option<String>,
}

// retrieve_batch's provider branches in its own order
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchReadPlan {
    // scenario 1: the id carries its model, whose credentials read the batch
    Model {
        model: String,
    },
    // a unified id, or enable_loadbalancing_on_batch_endpoints is True: Router.aretrieve_batch
    Router,
    // scenario 3: the first truthy provider source, else openai, over its own environment
    Provider {
        requested: Option<String>,
        provider: String,
    },
}

#[must_use]
pub fn plan(
    ids: &BatchReadIds,
    loadbalancing: Option<bool>,
    providers: BatchReadProviders,
) -> BatchReadPlan {
    if let Some(model) = &ids.model_from_id {
        return BatchReadPlan::Model {
            model: model.clone(),
        };
    }
    if loadbalancing == Some(true) || ids.unified_batch_id.is_some() {
        return BatchReadPlan::Router;
    }
    let BatchReadProviders {
        path,
        header,
        query,
    } = providers;
    let (requested, provider) = provider_choice([path, header], query);
    BatchReadPlan::Provider {
        requested,
        provider,
    }
}

// `first or ... or last` answers the last source as given when no earlier one is truthy, so an empty last source still requests; openai serves an empty request
#[must_use]
pub fn provider_choice<const SOURCES: usize>(
    truthy: [Option<String>; SOURCES],
    last: Option<String>,
) -> (Option<String>, String) {
    let requested = truthy
        .into_iter()
        .flatten()
        .find(|name| !name.is_empty())
        .or(last);
    let provider = requested
        .clone()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| DEFAULT_PROVIDER.to_owned());
    (requested, provider)
}
