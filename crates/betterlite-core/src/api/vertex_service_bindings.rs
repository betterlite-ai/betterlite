use std::convert::Infallible;

use betterlite_context::error::ContextError;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_context::provider_message_primitives::{Record, developer_to_system};
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource;
use betterlite_prompts::arguments::json::{Json, Object};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::api_boundaries::ApiLimits;
use super::file_storage_contracts::batch::{BatchBodyError, responses_batch_to_chat_body};
use super::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use super::responses_chat_options::RequestAssembly;
use super::responses_chat_options::capabilities::CompletionBridgeProbe;

mod tests;

#[derive(Debug, Error)]
pub enum ProjectionError {
    #[error(transparent)]
    Batch(#[from] BatchBodyError),
    #[error(transparent)]
    Message(#[from] ContextError),
    #[error(transparent)]
    Record(#[from] ResponseRewriteError),
}

// Each JSONL row gets a fresh assembly so stream options cannot leak between requests.
pub struct BatchProjection<'call> {
    pub limits: ApiLimits,
    pub cache: &'call DualLocalCache,
    pub parameters: &'call (dyn SupportedParameterSource<Error = Infallible> + Sync),
    pub probe: &'call (dyn CompletionBridgeProbe + Sync),
}

impl BatchProjection<'_> {
    pub fn chat_body(&self, provider: &str, body: &Object) -> Result<Object, ProjectionError> {
        let mut assembly = RequestAssembly {
            limits: self.limits,
            cache: self.cache,
            parameters: self.parameters,
            probe: self.probe,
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
