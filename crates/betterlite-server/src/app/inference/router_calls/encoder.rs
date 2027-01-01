use std::sync::Weak;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AttemptScope, SyncAnswer};
use betterlite_sdk::router_single_calls::{AsyncCall, BlockingCall, RouterSingleCalls};
use betterlite_semantic::{EmbedError, Embedder, Vector};
use betterlite_server_mcp::mcp::search_handlers::ports::RouterEmbedders;

use super::embedder::{answer_vectors, async_body};

mod tests;

const GONE: &str = "the router calls are gone";

// the two router calls LiteLLMRouterEncoder makes: encode_queries and encode_documents block, their a-prefixed twins await
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderCall {
    Embedding,
    Aembedding,
}

// LiteLLMRouterEncoder over the proxy router: the texts as one list and the model, with no metadata, no hook and no cut.
// The calls are weak, since the filter that holds the encoder sits in the slot the router's logging reads.
#[derive(Clone)]
pub struct RouterEncoder {
    pub single: Weak<RouterSingleCalls>,
    pub call: EncoderCall,
}

struct ModelEncoder {
    encoder: RouterEncoder,
    model: String,
}

impl RouterEmbedders for RouterEncoder {
    fn embedder(&self, embedding_model: &str) -> Box<dyn Embedder> {
        Box::new(ModelEncoder {
            encoder: self.clone(),
            model: embedding_model.to_owned(),
        })
    }
}

#[async_trait]
impl Embedder for ModelEncoder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vector>, EmbedError> {
        let single = self
            .encoder
            .single
            .upgrade()
            .ok_or_else(|| EmbedError::Other(GONE.to_owned()))?;
        let input = Json::List(texts.iter().cloned().map(Json::Text).collect());
        let answered = match self.encoder.call {
            EncoderCall::Embedding => single
                .blocking_call(
                    &self.model,
                    BlockingCall::Embedding(input),
                    RequestMap::new(),
                )
                .await
                .map(|answer| match answer {
                    SyncAnswer::Response(body) => Some(body),
                    SyncAnswer::Stream(_) => None,
                }),
            EncoderCall::Aembedding => {
                let scope = AttemptScope::default();
                let call = AsyncCall::Embedding(input);
                let answer = single
                    .async_call(&self.model, call, RequestMap::new(), &scope)
                    .await;
                answer.map(async_body)
            }
        };
        answer_vectors(Ok(answered.map_err(router_failure)?))
    }
}

// the encoder lets the router's exception through, so a classified failure keeps its status; a plain exception carries none
fn router_failure(error: GenericError) -> EmbedError {
    match error {
        GenericError::Failed(failure) => {
            let class = failure.cause.class();
            let detail = failure.to_string();
            if matches!(class, ErrorClass::Unclassified(_)) {
                return EmbedError::Other(detail);
            }
            EmbedError::Http {
                status_code: class.metadata().status_code,
                detail,
            }
        }
        unknown @ GenericError::UnknownCallType(_) => EmbedError::Other(unknown.to_string()),
    }
}
