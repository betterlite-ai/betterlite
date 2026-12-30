use crate::call_ports::errors::router_from_generic;
use crate::call_ports::support::text_of;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_models::decisions::Json;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_provider::api::vector_store_contracts::config::{
    EmbeddingEntry, Params, VectorStoreEmbeddingExecutor,
};
use betterlite_provider::api::vector_store_contracts::error::BaseLlmException;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_call_types::ports::EmbeddingFactory;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope, SyncAnswer};
use betterlite_sdk::router_single_calls::{AsyncCall, BlockingCall, RouterSingleCalls};
use betterlite_transcribe::vector_store_contracts::executor::DirectEmbeddingExecutor;
use betterlite_transcribe::vector_store_contracts::metadata::vector_store_request_metadata;
use betterlite_transcribe::vector_store_contracts::router::{
    RouterEmbeddingExecutor, VectorStoreRouter,
};
use opentelemetry::Context;
use std::sync::Arc;

// The provider depends on the SDK through Bedrock, so its executor type stays on this side of the port.
pub struct VectorContext {
    pub router: Option<Arc<RouterCallTypes>>,
    pub embedding: Arc<dyn VectorStoreEmbeddingExecutor>,
}

pub struct VectorAdapter {
    pub source: Arc<dyn RouterSource>,
    pub single: Arc<RouterSingleCalls>,
    pub direct: Arc<dyn Fn() -> Result<DirectEmbeddingExecutor, GenericError> + Send + Sync>,
}
pub(super) struct Embeddings {
    pub(super) source: Arc<dyn RouterSource>,
    pub(super) single: Arc<RouterSingleCalls>,
}
impl EmbeddingFactory for VectorAdapter {
    fn build(
        &self,
        request: &RequestMap,
        router: Option<Arc<RouterCallTypes>>,
    ) -> Result<Context, GenericError> {
        let _router = self.source.current()?;
        let fields = request
            .iter()
            .filter(|(key, _)| matches!(key.as_str(), "metadata" | "litellm_metadata"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let embedding = Arc::new(RouterEmbeddingExecutor {
            router: Embeddings {
                source: Arc::clone(&self.source),
                single: Arc::clone(&self.single),
            },
            metadata: vector_store_request_metadata(&fields),
            direct: (self.direct)()?,
        });
        Ok(Context::current_with_value(VectorContext {
            router,
            embedding,
        }))
    }
}

fn failed(error: GenericError) -> BaseLlmException {
    let message = error.to_string();
    let status_code = router_from_generic(error).class.metadata().status_code;
    BaseLlmException {
        status_code,
        message,
        headers: Params::new(),
    }
}
#[async_trait]
impl VectorStoreRouter for Embeddings {
    fn resolved_litellm_models(&self, model: &str, team_id: Option<&str>) -> Vec<String> {
        let Ok(router) = self.source.current() else {
            return Vec::new();
        };
        router
            .catalog_queries(&router.catalog_snapshot(), &router.indexes_snapshot())
            .resolved_litellm_models(model, team_id)
            .unwrap_or_default()
    }

    fn model_list(&self) -> Vec<ModelDeployment> {
        let Ok(router) = self.source.current() else {
            return Vec::new();
        };
        // The embedding contract tests the served name only. Credentials stay on the selected deployment.
        router
            .catalog_snapshot()
            .models
            .iter()
            .map(|row| ModelDeployment {
                model_name: row.model_name.clone(),
                model_info: ModelInfo::default(),
                litellm_params: LiteLlmParams {
                    model: text_of(&row.litellm_params, "model").map(str::to_owned),
                    api_base: None,
                    api_key: None,
                    api_version: None,
                    ssl_verify: None,
                    timeout: None,
                    stream_timeout: None,
                    max_retries: None,
                    rpm: None,
                    tpm: None,
                    weight: None,
                },
            })
            .collect()
    }

    async fn embedding(
        &self,
        entry: EmbeddingEntry,
        model: &str,
        input: &[String],
        configuration: Params,
    ) -> Result<EmbeddingResponse, BaseLlmException> {
        let values = Json::List(input.iter().cloned().map(Json::Text).collect());
        let args = configuration.into_iter().collect();
        let body = self
            .request(entry, model, values, args)
            .await
            .map_err(failed)?;
        serde_json::to_vec(&body)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(|error| BaseLlmException {
                message: error.to_string(),
                status_code: 500,
                headers: Params::new(),
            })
    }
}
impl Embeddings {
    async fn request(
        &self,
        entry: EmbeddingEntry,
        model: &str,
        values: Json,
        args: RequestMap,
    ) -> Result<Box<Json>, GenericError> {
        match entry {
            EmbeddingEntry::Embedding => {
                let outcome = self
                    .single
                    .blocking_call(model, BlockingCall::Embedding(values), args)
                    .await?;
                match outcome {
                    SyncAnswer::Response(body) => return Ok(body),
                    SyncAnswer::Stream(mut stream) => {
                        stream.close();
                    }
                }
            }
            EmbeddingEntry::Aembedding => {
                let scope = AttemptScope::default();
                let result = self
                    .single
                    .async_call(model, AsyncCall::Embedding(values), args, &scope)
                    .await?;
                match result {
                    AsyncAnswer::Response(body) => return Ok(body),
                    AsyncAnswer::Stream(mut stream) => {
                        stream.close().await;
                    }
                }
            }
        }
        Err(GenericError::from(plain_error(
            "unexpected embedding stream",
        )))
    }
}
