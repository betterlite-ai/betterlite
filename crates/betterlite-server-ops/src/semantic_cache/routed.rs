use async_trait::async_trait;
use betterlite_error::parse::extract_facts;
use betterlite_error::status::status_error_class;
use betterlite_models::decisions::{Extra, Json};
use betterlite_router::semantic_embeddings::EmbeddingFailure as _;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_single_calls::{AsyncCall, CallResult, RouterSingleCalls};

use super::dispatch::Providers;
use super::embedder::CallError;

#[async_trait]
pub trait RoutedEmbeddings: Send + Sync {
    async fn embed(&self, model: &str, input: Json, fields: Extra) -> CallResult;
}

#[async_trait]
impl RoutedEmbeddings for RouterSingleCalls {
    async fn embed(&self, model: &str, input: Json, fields: Extra) -> CallResult {
        self.async_call(
            model,
            AsyncCall::Embedding(input),
            fields,
            &AttemptScope::default(),
        )
        .await
    }
}

fn failure(error: &CallError) -> GenericError {
    let facts = extract_facts(&[], error.status_code());
    let message = "semantic cache embedding failed";
    let class =
        status_error_class(&facts, message, "", None, None).unwrap_or_else(|| plain_error(message));
    GenericError::from(class)
}

#[async_trait]
impl GenericCallExecutor for Providers {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let reply = self
            .embed(request.args)
            .await
            .map_err(|error| failure(&error))?;
        let body = serde_json::to_value(reply)
            .and_then(serde_json::from_value)
            .map_err(|error| failure(&CallError::Decode(error)))?;
        Ok(GenericOutcome::Json(body))
    }
}
