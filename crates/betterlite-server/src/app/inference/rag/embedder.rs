use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_rag::s3_vectors_workflow::dimension::{EmbedError, RagEmbedder};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_single_calls::AsyncCall;
use serde::Deserialize;

use crate::app::inference::router_calls::router_calls;
use crate::state::ServerState;

// base_ingestion's router.aembedding, over the router the proxy serves at the call
pub(super) struct RouterEmbedding(pub(super) Arc<ServerState>);

#[derive(Deserialize)]
struct Embedded {
    data: Vec<EmbeddedItem>,
}

#[derive(Deserialize)]
struct EmbeddedItem {
    embedding: Vec<f64>,
}

#[async_trait]
impl RagEmbedder for RouterEmbedding {
    async fn embed(&self, model: &str, input: Vec<String>) -> Result<Vec<Vec<f64>>, EmbedError> {
        let failed = |message: String| EmbedError::Failed {
            model: model.to_owned(),
            message,
        };
        let calls = router_calls(&self.0).map_err(|error| failed(error.to_string()))?;
        let texts = Json::List(input.into_iter().map(Json::Text).collect());
        let answer = calls
            .single
            .async_call(
                model,
                AsyncCall::Embedding(texts),
                RequestMap::new(),
                &AttemptScope::default(),
            )
            .await
            .map_err(|error| failed(error.to_string()))?;
        let AsyncAnswer::Response(body) = answer else {
            return Err(failed(String::from("the router answered with a stream")));
        };
        let parsed: Embedded = serde_json::to_value(&body)
            .and_then(serde_json::from_value)
            .map_err(|error| failed(error.to_string()))?;
        Ok(parsed.data.into_iter().map(|item| item.embedding).collect())
    }
}
