use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use betterlite_semantic::{EmbedError, Embedder, Vector};
use betterlite_server_mcp::mcp::search_handlers::ports::RouterEmbedders;

use super::embedder::{answer_vectors, async_body};
use super::route_embedder::{Embed, route_embed};

mod tests;

// the two router calls LiteLLMRouterEncoder makes: encode_queries and encode_documents block, their a-prefixed twins await
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderCall {
    Embedding,
    Aembedding,
}

// LiteLLMRouterEncoder over the proxy router: the texts as one list and the model, with no metadata, no hook and no cut
#[derive(Clone)]
pub struct RouterEncoder {
    pub single: Arc<RouterSingleCalls>,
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
        let single = self.encoder.single.as_ref();
        match self.encoder.call {
            EncoderCall::Embedding => {
                route_embed(single, &self.model, Embed::Documents(texts.to_vec())).await
            }
            EncoderCall::Aembedding => {
                let input = Json::List(texts.iter().cloned().map(Json::Text).collect());
                let scope = AttemptScope::default();
                let call = AsyncCall::Embedding(input);
                let answer = single
                    .async_call(&self.model, call, RequestMap::new(), &scope)
                    .await;
                answer_vectors(answer.map(async_body))
            }
        }
    }
}
