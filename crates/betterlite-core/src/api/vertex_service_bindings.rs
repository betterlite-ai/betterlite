use super::api_boundaries::ApiLimits;
use super::file_storage_contracts::batch::{BatchBodyError, responses_batch_to_chat_body};
use super::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use super::responses_chat_options::RequestAssembly;
use crate::shadow_requests::surfaces::environment::{NoBridge, NoParameters};
use betterlite_config::types::Config;
use betterlite_context::error::ContextError;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_context::provider_message_primitives::{Record, developer_to_system};
use betterlite_logging::python_json::dumps_object;
use betterlite_models::decisions::{Extra, Json as Param};
use betterlite_prompts::arguments::json::{Json, Object};
use serde::{Deserialize, Serialize};
use thiserror::Error;
mod tests;
#[derive(Debug, Error)]
#[error(transparent)]
pub enum ProjectionError {
    Batch(#[from] BatchBodyError),
    Message(#[from] ContextError),
    Record(#[from] ResponseRewriteError),
}

// Each JSONL row gets a fresh assembly so stream options cannot leak between requests.
pub struct BatchProjection<'call> {
    pub limits: ApiLimits,
    pub cache: &'call DualLocalCache,
}
impl BatchProjection<'_> {
    pub fn chat_body(&self, provider: &str, body: &Object) -> Result<Object, ProjectionError> {
        let mut assembly = RequestAssembly {
            limits: self.limits,
            cache: self.cache,
            parameters: &NoParameters,
            probe: &NoBridge,
            logging: None,
            route_all_openai_to_responses: false,
        };
        let request =
            responses_batch_to_chat_body(&transcode(body)?, Some(provider), &mut assembly)?;
        Ok(transcode(&request)?)
    }
}
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct Field(Json);
impl PartialEq<str> for Field {
    fn eq(&self, other: &str) -> bool {
        self.0.as_str() == Some(other)
    }
}

pub fn normalize_roles(messages: &[Object]) -> Result<Vec<Object>, ProjectionError> {
    let records: Vec<Record<Field>> = transcode(messages)?;
    let mapped = developer_to_system(records)?;
    Ok(transcode(&mapped)?)
}

pub const SLOT: &str = "_vertex_deployment_slot";

// The config sections preserve model_list order, including rows for other providers.
#[must_use]
pub fn deployment_fields(config: &Config, slot: usize) -> Option<Extra> {
    let sections = &config.sections;
    let buckets = sections.vertex_gcs_settings.deployments.get(slot)?;
    let pins = &sections.vertex_embedding_dispatch.deployments;
    let mut fields = pins.get(slot)?.0.clone();
    if let Some(Param::Object(account)) = fields.get("vertex_credentials") {
        let document = dumps_object(account);
        fields.insert("vertex_credentials".to_owned(), Param::Text(document));
    }
    for (name, value) in [
        ("gcs_bucket_name", &buckets.gcs_bucket_name),
        ("bucket_name", &buckets.bucket_name),
    ] {
        if let Some(text) = value {
            fields.insert(name.to_owned(), Param::Text(text.clone()));
        }
    }
    Some(fields)
}
